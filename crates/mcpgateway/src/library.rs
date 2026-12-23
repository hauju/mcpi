//! The saved server library, shared by the CLI and desktop gateway.
//!
//! Every row the desktop app knows is dialled the way the app dials it (same transport config,
//! same keychain credentials), snapshotted so the contract history keeps flowing, and put behind
//! `find_tools` / `call_tool` / `read_skill`. A client that connects to this process sees three tools instead of
//! every upstream's full definitions.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mcpclient::{Handle, Transport};
use mcprouter::{BoxFuture, ContractNote, Entry, ServerSkill, SkillFile, Upstreams};
use mcpstore::{ServerId, ServerRow, SnapshotOutcome, Store, TransportKind};
use rmcp::model::{CallToolResult, JsonObject, ResourceContents, SkillResource};
use serde::Deserialize;

use crate::holds::{self, Contract, HoldKind, Review};

/// Mirrors the desktop app's stored transport config. The store keeps it as opaque JSON; this
/// and `apps/mcpi/src/config.rs` are the two readers, and they must agree.
#[derive(Debug, Deserialize)]
struct StdioConfig {
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    cwd: Option<String>,
}

#[derive(Debug, Deserialize)]
struct HttpConfig {
    url: String,
    #[serde(default)]
    headers: BTreeMap<String, String>,
}

/// The keychain account the app stores a server's OAuth credentials under — reusing it is what
/// lets the CLI ride a session the app already authorised.
fn credential_key(server_id: ServerId) -> String {
    format!("server-{server_id}")
}

fn to_transport(row: &ServerRow) -> Result<Option<Transport>, String> {
    let bad = |e: serde_json::Error| format!("`{}` has an unreadable config: {e}", row.name);
    Ok(Some(match row.transport_kind {
        TransportKind::Stdio => {
            let c: StdioConfig = serde_json::from_value(row.config.clone()).map_err(bad)?;
            Transport::Stdio {
                command: c.command,
                args: c.args,
                env: c.env,
                cwd: c.cwd.map(PathBuf::from),
            }
        }
        TransportKind::Http => {
            let c: HttpConfig = serde_json::from_value(row.config.clone()).map_err(bad)?;
            Transport::Http {
                url: c.url,
                headers: c.headers,
                credential_key: Some(credential_key(row.id)),
            }
        }
        TransportKind::WebMcp => return Ok(None),
    }))
}

/// A server name as a tool-name prefix: MCP tool names are `[A-Za-z0-9_-]`.
fn prefix(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// The live sessions behind the gateway.
pub struct Live {
    entries: Vec<Entry>,
    handles: HashMap<String, Handle>,
    /// Gateway tool name → why it cannot be called yet.
    held: HashMap<String, String>,
    /// Server name → the instructions the user accepted.
    instructions: HashMap<String, String>,
    /// Skills agents may see, and behind them every accepted one.
    skills: Vec<ServerSkill>,
    skill_sources: Vec<SkillSource>,
    /// Upstreams whose contract moved since the app last saw them.
    pub notes: Vec<ContractNote>,
    pub reports: Vec<ServerReport>,
}

/// Where an accepted skill is read from.
struct SkillSource {
    server: String,
    handle: Handle,
    /// URI → the size and digest the user accepted.
    files: BTreeMap<String, SkillResource>,
    held: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerReport {
    pub id: ServerId,
    pub name: String,
    pub state: ServerState,
    /// Changed or new tools, skills and instructions waiting for the user.
    pub held: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerState {
    Connected {
        tools: usize,
    },
    NeedsAuth,
    Failed(String),
    InspectionOnly,
    Disabled,
    Connecting,
    Reconnecting {
        attempt: u32,
        retry_in_secs: u64,
        error: String,
    },
}

/// A gateway-owned session can also be borrowed by the inspector.
#[derive(Clone)]
pub struct Session {
    pub handle: Handle,
    pub snapshot: mcpclient::Snapshot,
    pub instructions: Option<String>,
    pub outcome: Option<SnapshotOutcome>,
    pub tools: Vec<rmcp::model::Tool>,
    /// What this session's server advertised when it connected.
    pub(crate) contract: Contract,
    /// What the user accepted of it.
    pub(crate) accepted: Contract,
    pub(crate) revision: i64,
}

pub(crate) type ToolNames = HashMap<(ServerId, String), String>;

pub(crate) async fn connect_server(store: &Store, row: &ServerRow) -> Result<Session, ServerState> {
    if row.transport_kind == TransportKind::WebMcp {
        return Err(ServerState::InspectionOnly);
    }
    if !row.gateway_enabled {
        return Err(ServerState::Disabled);
    }
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        let transport = to_transport(row)
            .map_err(ServerState::Failed)?
            .ok_or(ServerState::InspectionOnly)?;
        let (handle, info) = Handle::connect(&transport).await.map_err(|e| match e {
            mcpclient::Error::AuthRequired { .. } => ServerState::NeedsAuth,
            e => ServerState::Failed(e.to_string()),
        })?;
        let tools = handle
            .list_tools()
            .await
            .map_err(|e| ServerState::Failed(e.to_string()))?;
        let snapshot = handle
            .snapshot()
            .await
            .map_err(|e| ServerState::Failed(e.to_string()))?;
        let contract = Contract::of(&tools, &snapshot, info.instructions.as_deref());
        // Fails the connection rather than serving tools nobody could check.
        let review = contract
            .and_then(|contract| {
                let value = serde_json::to_value(&contract).map_err(|e| e.to_string())?;
                let stored = store
                    .observe_gateway_contract(row.id, &value)
                    .map_err(|e| e.to_string())?;
                Ok((contract, Review::from_stored(stored)?))
            })
            .map_err(|e| ServerState::Failed(format!("Could not check its contract: {e}")));
        let (contract, review) = match review {
            Ok(checked) => checked,
            Err(state) => {
                let _ = handle.shutdown().await;
                return Err(state);
            }
        };
        let outcome = match store.record_snapshot(row.id, &snapshot) {
            Ok(outcome) => Some(outcome),
            Err(e) => {
                eprintln!("`{}`: could not record its snapshot: {e}", row.name);
                None
            }
        };
        let _ = store.mark_connected(row.id);
        Ok(Session {
            handle,
            snapshot,
            tools,
            outcome,
            instructions: info.instructions.clone(),
            contract,
            accepted: review.accepted,
            revision: review.revision,
        })
    })
    .await
    .unwrap_or_else(|_| {
        Err(ServerState::Failed(
            "Connection timed out after 30 seconds.".into(),
        ))
    })
}

impl Live {
    pub async fn connect(store: &Store, only: &[String]) -> Result<Self, String> {
        let rows: Vec<_> = store
            .list_servers()
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter(|r| only.is_empty() || only.contains(&r.name))
            .collect();
        if rows.is_empty() {
            return Err("No saved servers match. Add a server in mcpi first.".into());
        }
        let mut sessions = Vec::new();
        let mut reports = Vec::new();
        for row in rows {
            let result = connect_server(store, &row).await;
            if let Err(state) = &result {
                reports.push(ServerReport {
                    id: row.id,
                    name: row.name.clone(),
                    state: state.clone(),
                    held: 0,
                });
            }
            match result {
                Ok(session) => {
                    eprintln!("connected `{}`: {} tools", row.name, session.tools.len());
                    sessions.push((row, session));
                }
                Err(state) => eprintln!("skipping `{}`: {state:?}", row.name),
            }
        }
        if sessions.is_empty() {
            return Err("no upstream could be connected".into());
        }
        let mut live = Self::catalog(&sessions, &mut ToolNames::new());
        live.reports.extend(reports);
        Ok(live)
    }

    /// Keep assigned names reserved for the service's lifetime: removing one
    /// server must never redirect an old tool name to a different server.
    pub(crate) fn catalog(sessions: &[(ServerRow, Session)], names: &mut ToolNames) -> Self {
        let mut counts = HashMap::new();
        for (_, session) in sessions {
            for tool in &session.tools {
                *counts.entry(tool.name.to_string()).or_insert(0) += 1;
            }
        }
        let mut entries = Vec::new();
        let mut handles = HashMap::new();
        let mut held = HashMap::new();
        let mut instructions = HashMap::new();
        let mut skills = Vec::new();
        let mut skill_sources = Vec::new();
        let mut notes = Vec::new();
        let mut reports = Vec::new();
        for (row, session) in sessions {
            if let Some(SnapshotOutcome::Changed { diff, .. }) = &session.outcome {
                notes.push(ContractNote::from_diff(&row.name, diff));
            }
            let waiting = holds::holds(&session.accepted, &session.contract);
            reports.push(ServerReport {
                id: row.id,
                name: row.name.clone(),
                state: ServerState::Connected {
                    tools: session.tools.len(),
                },
                held: waiting.len(),
            });
            // Dropped by the server means dropped here; changed means the accepted text.
            if session.contract.instructions.is_some()
                && let Some(text) = &session.accepted.instructions
            {
                instructions.insert(row.name.clone(), text.clone());
            }
            for (uri, skill) in &session.accepted.skills {
                let Ok(files) = serde_json::from_value(skill["resources"].clone()) else {
                    continue;
                };
                if !session.contract.skills.contains_key(uri) {
                    continue;
                }
                let held = waiting
                    .iter()
                    .any(|h| h.kind == HoldKind::Skill && h.id == *uri);
                // Only a digest was accepted, not the old text, so a changed skill has nothing
                // left to show.
                if !held {
                    let field = |name| skill["frontmatter"][name].as_str().unwrap_or_default();
                    skills.push(ServerSkill {
                        server: row.name.clone(),
                        uri: uri.clone(),
                        name: field("name").to_string(),
                        description: field("description").to_string(),
                    });
                }
                skill_sources.push(SkillSource {
                    server: row.name.clone(),
                    handle: session.handle.clone(),
                    files,
                    held,
                });
            }
            for tool in &session.tools {
                // Always the accepted definition; a tool without one is new, and stays hidden.
                let Some(tool) = session
                    .accepted
                    .tools
                    .get(tool.name.as_ref())
                    .and_then(|t| serde_json::from_value::<rmcp::model::Tool>(t.clone()).ok())
                else {
                    continue;
                };
                let identity = (row.id, tool.name.to_string());
                let key = if let Some(key) = names.get(&identity) {
                    key.clone()
                } else {
                    let mut key = if counts[tool.name.as_ref()] > 1 {
                        format!("{}__{}", prefix(&row.name), tool.name)
                    } else {
                        tool.name.to_string()
                    };
                    while names.values().any(|assigned| assigned == &key) {
                        key = format!("s{}__{}", row.id, key);
                    }
                    names.insert(identity, key.clone());
                    key
                };
                handles.insert(key.clone(), session.handle.clone());
                if waiting
                    .iter()
                    .any(|h| h.kind == HoldKind::Tool && h.id == tool.name)
                {
                    held.insert(
                        key.clone(),
                        format!(
                            "On hold: `{}` changed this tool since the user last accepted it. \
                             It cannot run until the user reviews and accepts the change in mcpi. \
                             Tell them, and do not work around it with another tool.",
                            row.name
                        ),
                    );
                }
                entries.push(Entry {
                    key,
                    server: row.name.clone(),
                    tool,
                });
            }
        }
        Self {
            entries,
            handles,
            held,
            instructions,
            skills,
            skill_sources,
            notes,
            reports,
        }
    }
}

impl Upstreams for Live {
    fn entries(&self) -> &[Entry] {
        &self.entries
    }

    fn held(&self, key: &str) -> Option<&str> {
        self.held.get(key).map(String::as_str)
    }

    fn instructions(&self, server: &str) -> Option<&str> {
        self.instructions.get(server).map(String::as_str)
    }

    fn skills(&self) -> &[ServerSkill] {
        &self.skills
    }

    fn read_skill<'a>(
        &'a self,
        server: &'a str,
        uri: &'a str,
    ) -> BoxFuture<'a, Result<SkillFile, String>> {
        Box::pin(async move {
            let (source, file) = self
                .skill_sources
                .iter()
                .filter(|s| s.server == server)
                .find_map(|s| Some((s, s.files.get(uri)?)))
                .ok_or_else(|| {
                    format!("no skill file `{uri}` on `{server}`; find_tools lists the skills")
                })?;
            if source.held {
                return Err(format!(
                    "On hold: `{server}` changed this skill since the user last accepted it. It \
                     cannot be read until the user reviews and accepts the change in mcpi. Tell \
                     them."
                ));
            }
            let read = source
                .handle
                .read_resource(uri)
                .await
                .map_err(|e| format!("`{server}` did not return the file: {e}"))?;
            let [ResourceContents::TextResourceContents { text, .. }] = read.contents.as_slice()
            else {
                return Err(format!("`{uri}` is not a text file"));
            };
            file.verify(text.as_bytes()).map_err(|e| {
                format!(
                    "Withheld: `{server}` returned a file that differs from the one the user \
                     accepted ({e}). Tell them."
                )
            })?;
            Ok(SkillFile {
                text: text.clone(),
                others: source.files.keys().filter(|f| *f != uri).cloned().collect(),
            })
        })
    }

    fn call<'a>(
        &'a self,
        key: &'a str,
        arguments: Option<JsonObject>,
    ) -> BoxFuture<'a, Result<CallToolResult, String>> {
        Box::pin(async move {
            let entry = self
                .entries
                .iter()
                .find(|e| e.key == key)
                .ok_or_else(|| format!("unknown tool {key}"))?;
            let handle = self
                .handles
                .get(&entry.key)
                .ok_or_else(|| format!("no session for {}", entry.server))?;
            handle
                .call_tool(&entry.tool.name, arguments.unwrap_or_default())
                .await
                .map_err(|e| e.to_string())
        })
    }
}

/// Where `serve` logs by default: next to the store, so the app can read it later.
pub fn default_log_path(store: &Path) -> PathBuf {
    store
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("router.jsonl")
}

/// Read `key` from a `KEY=value` `.env` in the current directory, for local runs.
pub fn dotenv_value(key: &str) -> Option<String> {
    let text = std::fs::read_to_string(".env").ok()?;
    text.lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .find_map(|line| {
            let (k, v) = line.split_once('=')?;
            (k.trim() == key).then(|| v.trim().trim_matches('"').trim_matches('\'').to_string())
        })
}

/// The ranking model for `api_key`, or `None` when it is missing or blank: keyword search.
pub fn jev(api_key: Option<String>) -> Result<Option<mcprouter::Jev>, String> {
    api_key
        .filter(|key| !key.trim().is_empty())
        .map(|key| mcprouter::Jev::new(key, mcprouter::jev::DEFAULT_MODEL))
        .transpose()
        .map_err(|e| e.to_string())
}

pub fn shared(live: Live) -> Arc<dyn Upstreams> {
    Arc::new(live)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_or_blank_key_means_keyword_search() {
        assert!(jev(None).unwrap().is_none());
        assert!(jev(Some("  ".into())).unwrap().is_none());
        assert!(jev(Some("key".into())).unwrap().is_some());
    }

    #[test]
    fn prefix_keeps_tool_name_charset() {
        assert_eq!(prefix("my server (prod)"), "my_server__prod_");
        assert_eq!(prefix("ok-name_1"), "ok-name_1");
    }

    #[test]
    fn transports_mirror_the_app() {
        let row = ServerRow {
            id: 7,
            name: "x".into(),
            transport_kind: TransportKind::Http,
            config: serde_json::json!({"url": "https://h/mcp", "headers": {"A": "b"}}),
            created_at: chrono::Utc::now(),
            last_connected_at: None,
            gateway_enabled: true,
            gateway_hold: true,
            group_id: None,
        };
        match to_transport(&row).unwrap().unwrap() {
            Transport::Http {
                url,
                headers,
                credential_key,
            } => {
                assert_eq!(url, "https://h/mcp");
                assert_eq!(headers["A"], "b");
                assert_eq!(credential_key.as_deref(), Some("server-7"));
            }
            other => panic!("{other:?}"),
        }
    }
}
