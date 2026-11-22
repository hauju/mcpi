//! Turning a live session into a [`schemadiff::Snapshot`].

use std::collections::BTreeMap;
use std::sync::Arc;

use rmcp::model::{ClientRequest, CustomRequest, ServerCapabilities, ServerPeerInfo, ServerResult};
use rmcp::service::{Peer, RoleClient};
use schemadiff::Snapshot;
use serde::Serialize;
use serde_json::{Value, json};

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
    let (tools, resources, prompts) = tokio::join!(
        maybe(capabilities.tools.is_some(), peer.list_all_tools()),
        maybe(capabilities.resources.is_some(), peer.list_all_resources()),
        maybe(capabilities.prompts.is_some(), peer.list_all_prompts()),
    );

    let events = if supports_events(capabilities) {
        list_events(peer).await?
    } else {
        BTreeMap::new()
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
        tools: keyed(tools?, |t| t.name.to_string()),
        resources: keyed(resources?, |r| r.uri.clone()),
        prompts: keyed(prompts?, |p| p.name.clone()),
        events,
    })
}

/// The MCP events extension (SEP-3415).
const EVENTS_EXTENSION: &str = "io.modelcontextprotocol/events";

/// Pages `events/list` follows before giving up on a server that never stops.
const MAX_EVENT_PAGES: usize = 100;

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

/// Every event type, keyed by name. A failure fails the snapshot, as it does
/// for tools: an empty map would read as every event having been removed.
async fn list_events(peer: &Peer<RoleClient>) -> Result<BTreeMap<String, Value>> {
    let mut events = BTreeMap::new();
    let mut cursor: Option<Value> = None;
    for _ in 0..MAX_EVENT_PAGES {
        let params = cursor.take().map(|c| json!({ "cursor": c }));
        let request = ClientRequest::CustomRequest(CustomRequest::new("events/list", params));
        let page = match peer
            .send_request(request)
            .await
            .map_err(|e| Error::Request(e.to_string()))?
        {
            ServerResult::CustomResult(result) => result.0,
            other => to_value(&other),
        };
        let items = page["events"]
            .as_array()
            .ok_or_else(|| Error::Request("events/list returned no `events` array".into()))?;
        for event in items {
            if let Some(name) = event["name"].as_str() {
                events.insert(name.to_string(), event.clone());
            }
        }
        match page.get("nextCursor") {
            Some(next) if !next.is_null() => cursor = Some(next.clone()),
            _ => return Ok(events),
        }
    }
    Err(Error::Request(format!(
        "events/list returned more than {MAX_EVENT_PAGES} pages"
    )))
}

/// Await `fut` only when `supported`, otherwise yield an empty list.
async fn maybe<T>(
    supported: bool,
    fut: impl Future<Output = std::result::Result<Vec<T>, rmcp::service::ServiceError>>,
) -> Result<Vec<T>> {
    if !supported {
        return Ok(Vec::new());
    }
    fut.await.map_err(|e| Error::Request(e.to_string()))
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
