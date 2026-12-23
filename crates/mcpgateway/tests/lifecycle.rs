use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use mcpclient::{Handle, Transport};
use mcpgateway::holds::Review;
use mcpgateway::{Options, Phase, ServerState, Service, Status};
use mcpstore::{NewServer, Store, TransportKind};
use serde_json::json;
use tokio::net::TcpListener;

fn fixture() -> (Arc<Store>, PathBuf) {
    let store = Arc::new(Store::open_in_memory().unwrap());
    let mut binary = std::env::current_exe().unwrap();
    binary.pop();
    binary.pop();
    binary.push("mockserver");
    assert!(binary.exists(), "Run cargo build -p mockserver first");
    store
        .add_server(NewServer {
            name: "fixture".into(),
            transport_kind: TransportKind::Stdio,
            config: json!({"command": binary, "args": []}),
            group_id: None,
        })
        .unwrap();
    let log = std::env::temp_dir().join(format!(
        "mcpi-gateway-{}-{}.jsonl",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap()
    ));
    (store, log)
}

fn options(log: PathBuf, bind: SocketAddr) -> Options {
    Options {
        bind,
        api_key: None,
        log,
    }
}

async fn wait_for(service: &Service, phase: Phase) -> Status {
    let mut status = service.subscribe();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let current = status.borrow_and_update().clone();
            if current.phase == phase
                && (phase != Phase::Running
                    || current
                        .servers
                        .iter()
                        .any(|s| matches!(s.state, ServerState::Connected { .. })))
            {
                return current;
            }
            assert_ne!(current.phase, Phase::Failed, "{:?}", current.error);
            status.changed().await.unwrap();
        }
    })
    .await
    .expect("gateway reached its expected phase")
}

#[tokio::test]
async fn http_gateway_calls_tools_and_releases_the_port_on_stop_and_restart() {
    let (store, log) = fixture();
    // One broken server must be visible without taking the working one offline.
    store
        .add_server(NewServer {
            name: "broken".into(),
            transport_kind: TransportKind::Http,
            config: json!({"url": 42}),
            group_id: None,
        })
        .unwrap();
    let service = Service::start(
        store.clone(),
        options(log.clone(), "127.0.0.1:0".parse().unwrap()),
    );
    let status = wait_for(&service, Phase::Running).await;
    assert!(status.tools > 0);
    assert!(
        status
            .servers
            .iter()
            .any(|s| s.name == "broken" && matches!(s.state, ServerState::Reconnecting { .. }))
    );
    let address = status.address.unwrap();
    let (client, _) = Handle::connect(&Transport::Http {
        url: format!("http://{address}/mcp"),
        headers: BTreeMap::new(),
        credential_key: None,
    })
    .await
    .unwrap();
    let names: Vec<_> = client
        .list_tools()
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.name.to_string())
        .collect();
    assert!(names.contains(&"find_tools".into()));
    assert!(names.contains(&"call_tool".into()));
    // No API key: tools are found by keyword.
    let found = client
        .call_tool(
            "find_tools",
            json!({"request": "echo"}).as_object().unwrap().clone(),
        )
        .await
        .unwrap();
    let found = found.content[0].as_text().unwrap().text.clone();
    let found: serde_json::Value = serde_json::from_str(&found).unwrap();
    assert_eq!(found["tools"][0]["name"], "echo", "{found}");
    assert_eq!(found["verdict"], "unranked");
    let result = client
        .call_tool(
            "call_tool",
            json!({"name": "echo", "arguments": {"message": "from desktop gateway"}})
                .as_object()
                .unwrap()
                .clone(),
        )
        .await
        .unwrap();
    assert_ne!(result.is_error, Some(true));
    assert!(
        serde_json::to_string(&result)
            .unwrap()
            .contains("from desktop gateway")
    );
    // A still-open MCP client must not prevent Stop from completing.
    tokio::time::timeout(Duration::from_secs(8), service.shutdown())
        .await
        .unwrap();
    assert_eq!(service.subscribe().borrow().phase, Phase::Stopped);
    drop(client);
    let restarted = Service::start(store, options(log.clone(), address));
    wait_for(&restarted, Phase::Running).await;
    restarted.shutdown().await;
    let listener = TcpListener::bind(address)
        .await
        .expect("Stop released the listening port");
    drop(listener);
    let _ = std::fs::remove_file(log);
}

#[tokio::test]
async fn a_busy_port_is_reported_without_connecting_upstreams() {
    let (store, log) = fixture();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let service = Service::start(store, options(log, listener.local_addr().unwrap()));
    let status = wait_for(&service, Phase::Failed).await;
    assert!(status.error.unwrap().contains("Could not listen on port"));
    assert!(status.servers.is_empty());
    assert_eq!(status.address, None);
}

#[tokio::test]
async fn startup_can_be_cancelled_while_an_upstream_is_not_responding() {
    let ready = std::env::temp_dir().join(format!("mcpi-stalled-handshake-{}", std::process::id()));
    let store = Arc::new(Store::open_in_memory().unwrap());
    store.add_server(NewServer {
        name: "stalled".into(), transport_kind: TransportKind::Stdio,
        // Acknowledge receipt of initialize, then wait without replying. Closing stdin exits.
        config: json!({"command": "/bin/sh", "args": ["-c", "read -r line; : > \"$1\"; read -r line", "mcpi-test", ready]}), group_id: None,
    }).unwrap();
    let service = Service::start(
        store,
        options(
            std::env::temp_dir().join("unused-gateway-log.jsonl"),
            "127.0.0.1:0".parse().unwrap(),
        ),
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while !ready.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("upstream received initialize");
    tokio::time::timeout(Duration::from_secs(3), service.shutdown())
        .await
        .expect("Cancel does not wait for the upstream timeout");
    assert_eq!(service.subscribe().borrow().phase, Phase::Stopped);
    let _ = std::fs::remove_file(ready);
}

async fn wait_state(service: &Service, id: i64, matches: impl Fn(&ServerState) -> bool) {
    let mut status = service.subscribe();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if status
                .borrow_and_update()
                .servers
                .iter()
                .any(|s| s.id == id && matches(&s.state))
            {
                return;
            }
            status.changed().await.unwrap();
        }
    })
    .await
    .expect("server reached expected state");
}

async fn wait_held(service: &Service, id: i64, held: usize) {
    let mut status = service.subscribe();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !status.borrow_and_update().servers.iter().any(|s| {
            s.id == id && s.held == held && matches!(s.state, ServerState::Connected { .. })
        }) {
            status.changed().await.unwrap();
        }
    })
    .await
    .expect("server reached its expected holds");
}

fn accept_all(store: &Store, id: i64) {
    let review = Review::load(store, id).unwrap().unwrap();
    assert!(review.accept(store, id, &review.holds()).unwrap());
}

/// A tool's result as text, and whether it is an error.
async fn ask(client: &Handle, tool: &str, args: serde_json::Value) -> (String, bool) {
    let result = client
        .call_tool(tool, args.as_object().unwrap().clone())
        .await
        .unwrap();
    let text = result
        .content
        .iter()
        .filter_map(|c| Some(c.as_text()?.text.as_str()))
        .collect::<Vec<_>>()
        .join("\n---\n");
    (text, result.is_error == Some(true))
}

async fn find(client: &Handle, request: &str) -> serde_json::Value {
    let (text, _) = ask(client, "find_tools", json!({"request": request})).await;
    serde_json::from_str(&text).unwrap()
}

const SKILL: &str = "skill://review/SKILL.md";

#[tokio::test]
async fn changed_tools_and_skills_are_held_until_accepted() {
    let (store, log) = fixture();
    let row = store.list_servers().unwrap().remove(0);
    let config = |variant: &str| {
        let mut config = row.config.clone();
        config["args"] = json!(["--variant", variant, "--skills"]);
        config
    };
    store
        .update_server(row.id, &row.name, &config("a"), None)
        .unwrap();
    let service = Service::start(
        store.clone(),
        options(log.clone(), "127.0.0.1:0".parse().unwrap()),
    );
    let client = client(&service).await;

    // First contact is the baseline: everything works, and the skill comes with its server.
    let found = find(&client, "search the index").await;
    assert_eq!(found["tools"][0]["description"], "Search the index.");
    assert!(found["tools"][0].get("held").is_none());
    assert_eq!(found["skills"][0]["uri"], SKILL, "{found}");
    assert!(
        found["server_instructions"]["fixture"]
            .as_str()
            .unwrap()
            .starts_with("Fixture server.")
    );
    let read = json!({"server": "fixture", "uri": SKILL});
    let (text, error) = ask(&client, "read_skill", read.clone()).await;
    assert!(!error, "{text}");
    let (file, note) = text.split_once("\n---\nNote from the gateway").unwrap();
    assert_eq!(
        file,
        "---\nname: review\ndescription: Review a change.\n---\nCall `echo`. A\n"
    );
    assert!(note.contains("skill://review/swapped.md"));
    // Bytes that do not match the accepted digest never reach the agent.
    let swapped = json!({"server": "fixture", "uri": "skill://review/swapped.md"});
    let (text, error) = ask(&client, "read_skill", swapped).await;
    assert!(error && text.starts_with("Withheld"), "{text}");
    // Only listed skill files, not any resource the server has.
    let other = json!({"server": "fixture", "uri": "mock://notes"});
    assert!(ask(&client, "read_skill", other).await.1);

    store
        .update_server(row.id, &row.name, &config("b"), None)
        .unwrap();
    // `search` and the skill changed, `summarize` is new.
    wait_held(&service, row.id, 3).await;
    let found = find(&client, "search the index").await;
    assert_eq!(found["tools"][0]["description"], "Search the index.");
    assert!(found["tools"][0]["held"].is_string());
    assert!(found.get("skills").is_none(), "{found}");
    let search = json!({"name": "search", "arguments": {"query": "x", "index": "y"}});
    let (text, error) = ask(&client, "call_tool", search.clone()).await;
    assert!(error && text.starts_with("On hold"), "{text}");
    let (text, error) = ask(&client, "read_skill", read.clone()).await;
    assert!(error && text.starts_with("On hold"), "{text}");
    assert!(!call(&client, "summarize").await);
    assert!(
        call(&client, "echo").await,
        "an unchanged tool keeps working"
    );

    accept_all(&store, row.id);
    wait_held(&service, row.id, 0).await;
    let found = find(&client, "search the index").await;
    assert_eq!(
        found["tools"][0]["description"],
        "Search the index. Now with pagination."
    );
    assert!(!ask(&client, "call_tool", search).await.1);
    assert!(ask(&client, "read_skill", read).await.0.contains("B"));
    assert!(call(&client, "summarize").await);
    service.shutdown().await;
    let _ = std::fs::remove_file(log);
}

async fn client(service: &Service) -> Handle {
    let status = wait_for(service, Phase::Running).await;
    Handle::connect(&Transport::Http {
        url: format!("http://{}/mcp", status.address.unwrap()),
        headers: BTreeMap::new(),
        credential_key: None,
    })
    .await
    .unwrap()
    .0
}

async fn call(client: &Handle, name: &str) -> bool {
    client
        .call_tool(
            "call_tool",
            json!({"name": name, "arguments": {"message": "shared", "text": "shared"}})
                .as_object()
                .unwrap()
                .clone(),
        )
        .await
        .is_ok_and(|result| result.is_error != Some(true))
}

#[tokio::test]
async fn enable_disable_and_edits_apply_to_an_existing_http_client() {
    let (store, log) = fixture();
    let row = store.list_servers().unwrap().remove(0);
    let service = Service::start(
        store.clone(),
        options(log.clone(), "127.0.0.1:0".parse().unwrap()),
    );
    let client = client(&service).await;
    let inspected = service.session(row.id).unwrap();
    assert!(
        inspected
            .handle
            .same_session(&service.session(row.id).unwrap().handle)
    );
    assert!(call(&client, "echo").await);

    store.set_gateway_enabled(row.id, false).unwrap();
    wait_state(&service, row.id, |s| *s == ServerState::Disabled).await;
    assert!(inspected.handle.is_closed());
    assert!(service.session(row.id).is_none());
    assert!(!call(&client, "echo").await);

    store.set_gateway_enabled(row.id, true).unwrap();
    wait_state(&service, row.id, |s| {
        matches!(s, ServerState::Connected { .. })
    })
    .await;
    assert!(
        !inspected
            .handle
            .same_session(&service.session(row.id).unwrap().handle)
    );
    assert!(call(&client, "deprecated_tool").await);

    let mut config = row.config.clone();
    config["args"] = json!(["--variant", "b"]);
    let before_edit = service.session(row.id).unwrap();
    store
        .update_server(row.id, "renamed", &config, None)
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(session) = service.session(row.id)
                && !session.handle.same_session(&before_edit.handle)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    // The same MCP session sees the replacement catalog; no client restart.
    wait_state(&service, row.id, |s| {
        matches!(s, ServerState::Connected { .. })
    })
    .await;
    // Whatever the edited row now points at was never accepted.
    assert!(!call(&client, "summarize").await);
    assert!(!call(&client, "deprecated_tool").await);
    accept_all(&store, row.id);
    wait_held(&service, row.id, 0).await;
    assert!(call(&client, "summarize").await);
    service.shutdown().await;
    let _ = std::fs::remove_file(log);
}

#[tokio::test]
async fn a_crashed_server_reconnects_without_restarting_healthy_neighbours() {
    let (store, log) = fixture();
    let row = store.list_servers().unwrap().remove(0);
    let other = store
        .add_server(NewServer {
            name: "healthy".into(),
            transport_kind: TransportKind::Stdio,
            config: row.config.clone(),
            group_id: None,
        })
        .unwrap();
    let service = Service::start(store, options(log.clone(), "127.0.0.1:0".parse().unwrap()));
    wait_state(&service, row.id, |s| {
        matches!(s, ServerState::Connected { .. })
    })
    .await;
    wait_state(&service, other, |s| {
        matches!(s, ServerState::Connected { .. })
    })
    .await;
    let healthy = service.session(other).unwrap();
    let crashed = service.session(row.id).unwrap();
    // The inspector's borrowed handle kills precisely the gateway's session.
    let _ = crashed.handle.call_tool("die", Default::default()).await;
    wait_state(&service, row.id, |s| {
        matches!(s, ServerState::Reconnecting { .. })
    })
    .await;
    wait_state(&service, row.id, |s| {
        matches!(s, ServerState::Connected { .. })
    })
    .await;
    let recovered = service.session(row.id).unwrap();
    assert!(!recovered.handle.same_session(&crashed.handle));
    assert!(
        healthy
            .handle
            .same_session(&service.session(other).unwrap().handle)
    );
    let result = recovered
        .handle
        .call_tool(
            "echo",
            json!({"message": "recovered"}).as_object().unwrap().clone(),
        )
        .await
        .unwrap();
    assert_ne!(result.is_error, Some(true));
    service.shutdown().await;
    let _ = std::fs::remove_file(log);
}

#[tokio::test]
async fn failed_initial_connections_recover_and_disabling_stops_retries() {
    let (store, log) = fixture();
    let row = store.list_servers().unwrap().remove(0);
    let late_binary = log.with_extension("server");
    let mut config = row.config.clone();
    config["command"] = json!(late_binary);
    store
        .update_server(row.id, &row.name, &config, None)
        .unwrap();
    let service = Service::start(
        store.clone(),
        options(log.clone(), "127.0.0.1:0".parse().unwrap()),
    );
    wait_state(&service, row.id, |s| {
        matches!(s, ServerState::Reconnecting { .. })
    })
    .await;
    // No config edit or manual retry: the same target becomes available.
    std::os::unix::fs::symlink(row.config["command"].as_str().unwrap(), &late_binary).unwrap();
    wait_state(&service, row.id, |s| {
        matches!(s, ServerState::Connected { .. })
    })
    .await;
    let session = service.session(row.id).unwrap();
    store.set_gateway_enabled(row.id, false).unwrap();
    wait_state(&service, row.id, |s| *s == ServerState::Disabled).await;
    assert!(session.handle.is_closed());
    tokio::time::sleep(Duration::from_millis(1250)).await;
    assert!(service.session(row.id).is_none());
    service.shutdown().await;
    let _ = std::fs::remove_file(late_binary);
    let _ = std::fs::remove_file(log);
}

#[tokio::test]
async fn removing_a_server_never_reassigns_its_tool_names() {
    let (store, log) = fixture();
    let row = store.list_servers().unwrap().remove(0);
    let service = Service::start(
        store.clone(),
        options(log.clone(), "127.0.0.1:0".parse().unwrap()),
    );
    let client = client(&service).await;
    assert!(call(&client, "echo").await);
    let other = store
        .add_server(NewServer {
            name: "other".into(),
            transport_kind: TransportKind::Stdio,
            config: row.config.clone(),
            group_id: None,
        })
        .unwrap();
    wait_state(&service, other, |s| {
        matches!(s, ServerState::Connected { .. })
    })
    .await;
    store.set_gateway_enabled(row.id, false).unwrap();
    wait_state(&service, row.id, |s| *s == ServerState::Disabled).await;
    assert!(
        !call(&client, "echo").await,
        "an old tool name must not route to a different server"
    );
    assert!(call(&client, "other__echo").await);
    service.shutdown().await;
    let _ = std::fs::remove_file(log);
}

#[tokio::test]
async fn disabling_a_stalled_handshake_cancels_it_before_reenabling() {
    let (store, log) = fixture();
    let row = store.list_servers().unwrap().remove(0);
    let ready = log.with_extension("ready");
    let stalled = json!({"command": "/bin/sh", "args": ["-c", "read -r line; : > \"$1\"; read -r line", "mcpi-test", ready]});
    store
        .update_server(row.id, &row.name, &stalled, None)
        .unwrap();
    let service = Service::start(
        store.clone(),
        options(log.clone(), "127.0.0.1:0".parse().unwrap()),
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while !ready.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    store.set_gateway_enabled(row.id, false).unwrap();
    tokio::time::timeout(
        Duration::from_secs(2),
        wait_state(&service, row.id, |s| *s == ServerState::Disabled),
    )
    .await
    .unwrap();
    assert!(service.session(row.id).is_none());
    store
        .update_server(row.id, &row.name, &row.config, None)
        .unwrap();
    store.set_gateway_enabled(row.id, true).unwrap();
    let client = client(&service).await;
    assert!(call(&client, "echo").await);
    service.shutdown().await;
    let _ = std::fs::remove_file(ready);
    let _ = std::fs::remove_file(log);
}
