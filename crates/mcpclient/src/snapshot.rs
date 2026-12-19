//! Turning a live session into a [`schemadiff::Snapshot`].

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use rmcp::model::{
    ClientRequest, CustomRequest, ErrorData, PaginatedRequestParams, Prompt, Resource,
    ServerCapabilities, ServerPeerInfo, ServerResult, Skill, SkillResources, Tool,
};
use rmcp::service::{Peer, RoleClient, ServiceError};
use schemadiff::Snapshot;
use serde::Serialize;
use serde_json::Value;

use crate::{Error, Result};

pub(crate) async fn collect(
    peer: &Peer<RoleClient>,
    info: Option<Arc<ServerPeerInfo>>,
) -> Result<Snapshot> {
    let info = info.ok_or_else(|| Error::Connect("the server completed no handshake".into()))?;
    let capabilities = &info.capabilities;

    // Only ask for what the server said it has. Calling `resources/list` on a
    // server without the capability is an error, not an empty list, and would
    // otherwise fail the whole snapshot.
    // A failed `events/list` fails the snapshot, as a failed `tools/list`
    // does: an empty map would read as every event having been removed.
    let (tools, resources, prompts, events, skills) = tokio::join!(
        maybe(capabilities.tools.is_some(), all_tools(peer)),
        maybe(capabilities.resources.is_some(), all_resources(peer)),
        maybe(capabilities.prompts.is_some(), all_prompts(peer)),
        maybe(supports_events(capabilities), all_events(peer)),
        skills(peer, capabilities),
    );
    let (skills, skills_error) = match skills {
        Ok(skills) => (skills, None),
        Err(e) => {
            tracing::warn!("could not read the server's skills: {e}");
            (None, Some(e.to_string()))
        }
    };

    Ok(Snapshot {
        protocol_version: as_string(&info.protocol_version),
        // Optional: a discovery response is not required to identify itself.
        server_name: info
            .server_info
            .as_ref()
            .map(|i| i.name.clone())
            .unwrap_or_default(),
        server_version: info
            .server_info
            .as_ref()
            .map(|i| i.version.clone())
            .unwrap_or_default(),
        capabilities: to_value(capabilities),
        skills,
        skills_error,
        tools: keyed(tools?, |t| t.name.to_string()),
        resources: keyed(resources?, |r| r.uri.clone()),
        prompts: keyed(prompts?, |p| p.name.clone()),
        events: keyed(events?, |e| {
            e.get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        }),
    })
}

/// How long the skills may take. Well under a caller's deadline for the whole
/// connect (the hosted gateway allows 20s, handshake included), so a
/// `skills/list` that never answers does not cost the tools.
const SKILLS_DEADLINE: Duration = Duration::from_secs(8);

/// The advertised skills, or `None` without the extension.
///
/// Unlike the other lists, a failure here does not fail the snapshot: the
/// extension is new, and a server with one malformed skill still has tools
/// worth tracking. It fails as a whole, never entry by entry, because a
/// skipped skill would read as a removed one.
async fn skills(
    peer: &Peer<RoleClient>,
    capabilities: &ServerCapabilities,
) -> Result<Option<BTreeMap<String, Value>>> {
    if !capabilities.supports_skills() {
        return Ok(None);
    }
    if capabilities.resources.is_none() {
        return Err(Error::Request(
            "the skills extension requires the resources capability".into(),
        ));
    }
    let list = paged(|params| async move {
        let page = peer.list_skills(Some(params)).await?;
        Ok((page.skills, page.next_cursor))
    });
    let skills = tokio::time::timeout(SKILLS_DEADLINE, list)
        .await
        .map_err(|_| {
            Error::Request(format!(
                "skills/list did not finish within {}s",
                SKILLS_DEADLINE.as_secs()
            ))
        })?
        .map_err(crate::session::request_error)?;
    skill_manifests(skills).map(Some)
}

/// File order is incidental. Index files by advertised URI so a reshuffle
/// produces the same stored snapshot and digest.
fn skill_manifests(skills: Vec<Skill>) -> Result<BTreeMap<String, Value>> {
    let mut entries = BTreeMap::new();
    for skill in skills {
        skill
            .validate()
            .map_err(|e| Error::Request(e.to_string()))?;
        let mut entry = to_value(&skill);
        if let SkillResources::Files(files) = skill.resources {
            entry["resources"] = to_value(&keyed(files, |f| f.uri.clone()));
        }
        if entries.insert(skill.uri, entry).is_some() {
            return Err(Error::Request("skills/list repeated a skill URI".into()));
        }
    }
    Ok(entries)
}

/// Pages followed per list before giving up. rmcp's `list_all_*` follow
/// `next_cursor` for as long as the server hands one out, so a server that
/// always does would keep a hosted caller listing until memory ran out.
const MAX_PAGES: usize = 100;

/// Items kept per list, across every page.
const MAX_ITEMS: usize = 10_000;

/// Bytes kept per list, across every page, as the items serialize. One page
/// is already capped on a hosted connection, but a hundred of them are not.
const MAX_LIST_BYTES: usize = 16 * 1024 * 1024;

/// Follow `next_cursor` the way rmcp's `list_all_*` do, under both caps.
async fn paged<T, F, Fut>(mut page: F) -> std::result::Result<Vec<T>, ServiceError>
where
    T: Serialize,
    F: FnMut(PaginatedRequestParams) -> Fut,
    Fut: Future<Output = std::result::Result<(Vec<T>, Option<String>), ServiceError>>,
{
    let mut items = Vec::new();
    let mut bytes = 0;
    let mut cursor = None;
    for _ in 0..MAX_PAGES {
        let (batch, next) = page(PaginatedRequestParams::default().with_cursor(cursor)).await?;
        bytes += serde_json::to_vec(&batch).map_or(0, |b| b.len());
        items.extend(batch);
        if items.len() > MAX_ITEMS || bytes > MAX_LIST_BYTES {
            break;
        }
        match next {
            None => return Ok(items),
            next => cursor = next,
        }
    }
    Err(ServiceError::McpError(ErrorData::internal_error(
        format!(
            "the server listed more than {MAX_ITEMS} items, {} MiB or {MAX_PAGES} pages",
            MAX_LIST_BYTES / (1024 * 1024)
        ),
        None,
    )))
}

pub(crate) async fn all_tools(
    peer: &Peer<RoleClient>,
) -> std::result::Result<Vec<Tool>, ServiceError> {
    paged(|params| async move {
        let page = peer.list_tools(Some(params)).await?;
        Ok((page.tools, page.next_cursor))
    })
    .await
}

pub(crate) async fn all_resources(
    peer: &Peer<RoleClient>,
) -> std::result::Result<Vec<Resource>, ServiceError> {
    paged(|params| async move {
        let page = peer.list_resources(Some(params)).await?;
        Ok((page.resources, page.next_cursor))
    })
    .await
}

pub(crate) async fn all_prompts(
    peer: &Peer<RoleClient>,
) -> std::result::Result<Vec<Prompt>, ServiceError> {
    paged(|params| async move {
        let page = peer.list_prompts(Some(params)).await?;
        Ok((page.prompts, page.next_cursor))
    })
    .await
}

/// The MCP events extension (SEP-3415).
const EVENTS_EXTENSION: &str = "io.modelcontextprotocol/events";

/// Only the spec spelling is visible here: rmcp parses capabilities into a
/// typed struct with no catch-all, so OpenAI's top-level `events: {}` never
/// reaches this crate. A server advertising only that spelling has no events
/// in its snapshot.
fn supports_events(capabilities: &ServerCapabilities) -> bool {
    capabilities
        .extensions
        .as_ref()
        .is_some_and(|e| e.contains_key(EVENTS_EXTENSION))
}

/// Every event type, under the same caps as the other lists. rmcp has no
/// typed `events/list`, so it goes out as a custom request.
pub(crate) async fn all_events(
    peer: &Peer<RoleClient>,
) -> std::result::Result<Vec<Value>, ServiceError> {
    paged(|params| async move {
        let request = ClientRequest::CustomRequest(CustomRequest::new(
            "events/list",
            Some(to_value(&params)),
        ));
        // rmcp parses results into an untagged union; an extension result
        // lands in `CustomResult`, anything else serializes back unchanged.
        let page = match peer.send_request(request).await? {
            ServerResult::CustomResult(result) => result.0,
            other => to_value(&other),
        };
        let events = page
            .get("events")
            .and_then(Value::as_array)
            .cloned()
            .ok_or_else(|| {
                ServiceError::McpError(ErrorData::internal_error(
                    "events/list returned no `events` array",
                    None,
                ))
            })?;
        let next = page
            .get("nextCursor")
            .and_then(Value::as_str)
            .map(str::to_string);
        Ok((events, next))
    })
    .await
}

/// Await `fut` only when `supported`, otherwise yield an empty list.
async fn maybe<T>(
    supported: bool,
    fut: impl Future<Output = std::result::Result<Vec<T>, rmcp::service::ServiceError>>,
) -> Result<Vec<T>> {
    if !supported {
        return Ok(Vec::new());
    }
    fut.await.map_err(crate::session::request_error)
}

/// Index items by their identity, serialising each one whole.
///
/// Keeping the full object rather than a typed subset means a field added by a
/// future MCP revision still shows up in a diff instead of being dropped.
fn keyed<T: Serialize>(items: Vec<T>, key: impl Fn(&T) -> String) -> BTreeMap<String, Value> {
    items
        .into_iter()
        .map(|item| (key(&item), to_value(&item)))
        .collect()
}

fn to_value<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

fn as_string<T: Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

#[cfg(test)]
mod paging_tests {
    use super::*;

    #[tokio::test]
    async fn snapshots_skill_pages_without_requesting_the_files() {
        use rmcp::model::{ProtocolVersion, SkillResource};
        use serde_json::json;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let uri = "skill://review/SKILL.md";
        let reference = "skill://review/notes.md";
        let (a, b) = tokio::io::duplex(8192);
        let server = tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(b);
            let mut lines = BufReader::new(read).lines();
            while let Some(line) = lines.next_line().await.unwrap() {
                let request: Value = serde_json::from_str(&line).unwrap();
                let mut result = match request["method"].as_str().unwrap() {
                    "resources/list" => json!({"resources":[]}),
                    "skills/list" if request["params"]["cursor"].is_null() => json!({
                        "skills":[{"uri":uri, "frontmatter":{"name":"review","description":"Review changes"},
                            "resources":[SkillResource::from_bytes(reference,b"ref"),SkillResource::from_bytes(uri,b"body")]}],
                        "nextCursor":"page2",
                    }),
                    "skills/list" => {
                        json!({"skills":[{"uri":"skill://live/SKILL.md","frontmatter":{
                        "name":"live","description":"Live data"},"resources":"dynamic"}]})
                    }
                    other => panic!("unexpected method {other}"),
                };
                result["resultType"] = json!("complete");
                result["ttlMs"] = json!(0);
                result["cacheScope"] = json!("public");
                let response = json!({"jsonrpc":"2.0", "id":request["id"], "result":result});
                write
                    .write_all(format!("{response}\n").as_bytes())
                    .await
                    .unwrap();
            }
        });
        let capabilities = serde_json::from_value(json!({
            "resources":{}, "extensions":{"io.modelcontextprotocol/skills":{}}
        }))
        .unwrap();
        let info = ServerPeerInfo::new(ProtocolVersion::LATEST, capabilities);
        let client = rmcp::service::serve_directly::<RoleClient, _, _, _, _>((), a, Some(info));
        let snap = collect(&client, client.peer_info()).await.unwrap();
        let skills = snap.skills.unwrap();
        assert_eq!(skills.len(), 2);
        assert_eq!(skills[uri]["resources"][reference]["size"], 3);
        assert_eq!(skills["skill://live/SKILL.md"]["resources"], "dynamic");
        client.cancel().await.unwrap();
        server.await.unwrap();
    }

    #[test]
    fn manifest_order_is_stable_and_duplicate_skill_uris_fail() {
        use rmcp::model::{SkillFrontmatter, SkillResource};
        let uri = "skill://demo/SKILL.md";
        let mut files = vec![
            SkillResource::from_bytes(uri, b"body"),
            SkillResource::from_bytes("skill://demo/reference", b"ref"),
        ];
        let entry = |files| {
            Skill::new(
                uri,
                SkillFrontmatter::new("demo", "Test"),
                SkillResources::Files(files),
            )
        };
        let first = entry(files.clone());
        files.reverse();
        let reordered = entry(files);
        assert_eq!(
            skill_manifests(vec![first.clone()]).unwrap(),
            skill_manifests(vec![reordered.clone()]).unwrap()
        );
        assert!(skill_manifests(vec![first, reordered]).is_err());
    }

    /// One snapshot of a server with a tool, whose `skills/list` is `reply`
    /// (a `result` or an `error`), or never answered.
    async fn snapshot_with_skills_reply(reply: Option<Value>) -> Snapshot {
        use serde_json::json;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let (a, b) = tokio::io::duplex(8192);
        tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(b);
            let mut lines = BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let request: Value = serde_json::from_str(&line).unwrap();
                let mut response = match request["method"].as_str().unwrap() {
                    "tools/list" => json!({"result":{
                        "tools":[{"name":"search","inputSchema":{"type":"object"}}],
                        "resultType":"complete", "ttlMs":0, "cacheScope":"public"
                    }}),
                    "resources/list" => json!({"result":{
                        "resources":[], "resultType":"complete", "ttlMs":0, "cacheScope":"public"
                    }}),
                    "skills/list" => match &reply {
                        Some(reply) => reply.clone(),
                        None => continue,
                    },
                    _ => continue,
                };
                response["jsonrpc"] = json!("2.0");
                response["id"] = request["id"].clone();
                let _ = write.write_all(format!("{response}\n").as_bytes()).await;
            }
        });
        let capabilities = serde_json::from_value(json!({
            "tools":{}, "resources":{}, "extensions":{"io.modelcontextprotocol/skills":{}}
        }))
        .unwrap();
        let info = ServerPeerInfo::new(rmcp::model::ProtocolVersion::LATEST, capabilities);
        let client = rmcp::service::serve_directly::<RoleClient, _, _, _, _>((), a, Some(info));
        let snap = collect(&client, client.peer_info()).await.unwrap();
        client.cancel().await.unwrap();
        snap
    }

    #[tokio::test(start_paused = true)]
    async fn unreadable_skills_do_not_cost_the_tools() {
        use serde_json::json;
        let skill = |name: &str| {
            json!({"uri":format!("skill://{name}/SKILL.md"), "resources":"dynamic",
                "frontmatter":{"name":name,"description":"d"}})
        };
        let refused = json!({"error":{"code":-32603,"message":"boom"}});
        // One bad entry fails the list: skipping it would read as a removal.
        let malformed = json!({"result":{"skills":[skill("fine"), skill("Not Valid")],
            "resultType":"complete", "ttlMs":0, "cacheScope":"public"}});
        for (reply, reason) in [
            (Some(refused), "boom"),
            (Some(malformed), "Not Valid"),
            (None, "within 8s"),
        ] {
            let snap = snapshot_with_skills_reply(reply).await;
            assert!(snap.tools.contains_key("search"), "{reason}");
            assert_eq!(snap.skills, None, "{reason}");
            let error = snap.skills_error.unwrap();
            assert!(error.contains(reason), "{error}");
        }
    }

    /// A server that always has another page of `item`.
    async fn endless(item: String) -> std::result::Result<Vec<String>, ServiceError> {
        paged(|_| {
            let item = item.clone();
            async move { Ok((vec![item], Some("more".to_string()))) }
        })
        .await
    }

    #[tokio::test]
    async fn an_endless_cursor_stops_at_the_page_cap() {
        assert!(endless("x".into()).await.is_err());
    }

    #[tokio::test]
    async fn large_pages_stop_at_the_byte_cap_before_the_page_cap() {
        let mut pages = 0;
        let result = paged(|_| {
            pages += 1;
            async { Ok((vec!["x".repeat(1024 * 1024)], Some("more".to_string()))) }
        })
        .await;
        assert!(result.is_err());
        assert!(pages <= 17, "{pages}");
    }

    #[tokio::test]
    async fn a_finite_list_is_returned_whole() {
        let mut left = 3;
        let items = paged(|_| {
            left -= 1;
            let next = (left > 0).then(|| "more".to_string());
            async move { Ok((vec![1], next)) }
        })
        .await
        .unwrap();
        assert_eq!(items, [1, 1, 1]);
    }
}
