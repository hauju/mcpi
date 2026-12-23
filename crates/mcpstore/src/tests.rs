//! Every test runs against an in-memory database, so the suite needs no
//! fixtures on disk and no cleanup.

use std::collections::BTreeMap;

use schemadiff::{Severity, Snapshot};
use serde_json::json;

use super::*;

fn store() -> Store {
    Store::open_in_memory().expect("in-memory database opens")
}

fn stdio_server(name: &str) -> NewServer {
    NewServer {
        name: name.into(),
        transport_kind: TransportKind::Stdio,
        config: json!({ "command": "mockserver", "args": ["--variant", "a"] }),
        group_id: None,
    }
}

/// A snapshot with one tool, whose `query` property is optional or required.
fn snapshot_with(required: bool) -> Snapshot {
    let tool = json!({
        "name": "search",
        "inputSchema": {
            "type": "object",
            "properties": { "query": { "type": "string" } },
            "required": if required { json!(["query"]) } else { json!([]) },
        },
    });
    Snapshot {
        protocol_version: "2025-06-18".into(),
        server_name: "fixture".into(),
        server_version: "1.0.0".into(),
        capabilities: json!({ "tools": {} }),
        tools: BTreeMap::from([("search".to_string(), tool)]),
        ..Default::default()
    }
}

// ── Servers ─────────────────────────────────────────────────────────────────

#[test]
fn servers_round_trip() {
    let store = store();
    let id = store.add_server(stdio_server("Local")).unwrap();

    let row = store.get_server(id).unwrap();
    assert_eq!(row.name, "Local");
    assert_eq!(row.transport_kind, TransportKind::Stdio);
    assert_eq!(row.config["command"], "mockserver");
    assert!(row.last_connected_at.is_none());
    assert!(row.gateway_enabled);
}

#[test]
fn a_gateway_contract_is_accepted_only_as_it_was_read() {
    let store = store();
    let id = store.add_server(stdio_server("Local")).unwrap();
    assert!(store.gateway_review(id).unwrap().is_none());

    // The first contract is the baseline; seeing it again moves nothing.
    let first = store.observe_gateway_contract(id, &json!("one")).unwrap();
    assert_eq!(
        (&first.accepted, &first.current),
        (&json!("one"), &json!("one"))
    );
    let again = store.observe_gateway_contract(id, &json!("one")).unwrap();
    assert_eq!(again.revision, first.revision);

    let read = store.observe_gateway_contract(id, &json!("two")).unwrap();
    assert_eq!(
        (&read.accepted, &read.current),
        (&json!("one"), &json!("two"))
    );
    // It moves again after the user read it: that accept must not count.
    let moved = store.observe_gateway_contract(id, &json!("three")).unwrap();
    assert!(
        !store
            .accept_gateway_contract(id, read.revision, &read.current)
            .unwrap()
    );
    assert_eq!(store.gateway_review(id).unwrap().unwrap(), moved);
    assert!(
        store
            .accept_gateway_contract(id, moved.revision, &moved.current)
            .unwrap()
    );
    let accepted = store.gateway_review(id).unwrap().unwrap();
    assert_eq!(accepted.accepted, json!("three"));
    assert_eq!(
        store.gateway_review_revisions().unwrap()[&id],
        accepted.revision
    );
}

#[test]
fn turning_holds_off_accepts_now_and_later() {
    let store = store();
    let id = store.add_server(stdio_server("Local")).unwrap();
    store.observe_gateway_contract(id, &json!("one")).unwrap();
    store.observe_gateway_contract(id, &json!("two")).unwrap();
    store.set_gateway_hold(id, false).unwrap();
    assert!(!store.get_server(id).unwrap().gateway_hold);
    let released = store.gateway_review(id).unwrap().unwrap();
    assert_eq!(released.accepted, json!("two"));
    let later = store.observe_gateway_contract(id, &json!("three")).unwrap();
    assert_eq!(later.accepted, json!("three"));

    store.set_gateway_hold(id, true).unwrap();
    let held = store.observe_gateway_contract(id, &json!("four")).unwrap();
    assert_eq!(held.accepted, json!("three"));
    store.delete_server(id).unwrap();
    assert!(store.gateway_review(id).unwrap().is_none());
}

#[test]
fn gateway_exposure_survives_server_edits() {
    let store = store();
    let id = store.add_server(stdio_server("Local")).unwrap();
    store.set_gateway_enabled(id, false).unwrap();
    store
        .update_server(id, "Renamed", &json!({"command": "other"}), None)
        .unwrap();
    assert!(!store.get_server(id).unwrap().gateway_enabled);
    store.set_gateway_enabled(id, true).unwrap();
    assert!(store.get_server(id).unwrap().gateway_enabled);
    assert!(matches!(
        store.set_gateway_enabled(404, false),
        Err(Error::UnknownServer(404))
    ));
}

#[test]
fn servers_are_listed_case_insensitively_by_name() {
    let store = store();
    for name in ["zebra", "Apple", "mango"] {
        store.add_server(stdio_server(name)).unwrap();
    }
    let names: Vec<String> = store
        .list_servers()
        .unwrap()
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(names, ["Apple", "mango", "zebra"]);
}

#[test]
fn updating_and_deleting_an_unknown_server_is_an_error() {
    let store = store();
    assert!(matches!(
        store.update_server(404, "x", &json!({}), None),
        Err(Error::UnknownServer(404))
    ));
    assert!(matches!(
        store.delete_server(404),
        Err(Error::UnknownServer(404))
    ));
    assert!(matches!(
        store.get_server(404),
        Err(Error::UnknownServer(404))
    ));
}

#[test]
fn marking_connected_records_a_timestamp() {
    let store = store();
    let id = store.add_server(stdio_server("Local")).unwrap();
    store.mark_connected(id).unwrap();
    assert!(store.get_server(id).unwrap().last_connected_at.is_some());
}

#[test]
fn deleting_a_server_takes_its_snapshots_and_calls_with_it() {
    // Foreign keys are off by default in SQLite; this is the test that catches
    // the pragma going missing.
    let store = store();
    let id = store.add_server(stdio_server("Local")).unwrap();
    store.record_snapshot(id, &snapshot_with(false)).unwrap();
    store
        .record_call(NewCall {
            server_id: id,
            kind: CallKind::Tool,
            target: "search".into(),
            request: json!({}),
            response: json!({}),
            is_error: false,
            duration_ms: 1,
        })
        .unwrap();

    store.delete_server(id).unwrap();

    assert!(store.latest_snapshot(id).unwrap().is_none());
    assert!(store.calls(Some(id), 10).unwrap().is_empty());
}

// ── Snapshots ───────────────────────────────────────────────────────────────

#[test]
fn the_first_snapshot_has_nothing_to_compare_against() {
    let store = store();
    let id = store.add_server(stdio_server("Local")).unwrap();

    let outcome = store.record_snapshot(id, &snapshot_with(false)).unwrap();
    assert!(matches!(outcome, SnapshotOutcome::First { .. }));
    assert!(outcome.diff().is_none());
}

#[test]
fn an_identical_snapshot_writes_no_new_row() {
    // The whole point of the digest: reconnecting all day must not fill the
    // table with duplicates.
    let store = store();
    let id = store.add_server(stdio_server("Local")).unwrap();
    let snapshot = snapshot_with(false);

    let first = store.record_snapshot(id, &snapshot).unwrap();
    let second = store.record_snapshot(id, &snapshot).unwrap();
    let third = store.record_snapshot(id, &snapshot).unwrap();

    assert!(matches!(second, SnapshotOutcome::Unchanged { .. }));
    assert!(matches!(third, SnapshotOutcome::Unchanged { .. }));
    assert_eq!(second.id(), first.id());
    assert_eq!(store.snapshots(id, 10).unwrap().len(), 1);
}

#[test]
fn key_order_alone_does_not_count_as_a_change() {
    let store = store();
    let id = store.add_server(stdio_server("Local")).unwrap();

    let mut reordered = snapshot_with(false);
    let tool = reordered.tools.get_mut("search").unwrap();
    // Re-parse with the keys in a different textual order.
    *tool = serde_json::from_str(
        r#"{"inputSchema":{"required":[],"properties":{"query":{"type":"string"}},"type":"object"},"name":"search"}"#,
    )
    .unwrap();

    store.record_snapshot(id, &snapshot_with(false)).unwrap();
    let outcome = store.record_snapshot(id, &reordered).unwrap();

    assert!(
        matches!(outcome, SnapshotOutcome::Unchanged { .. }),
        "reordered keys must not register as a change, got {outcome:?}"
    );
}

#[test]
fn a_changed_snapshot_comes_back_with_a_classified_diff() {
    let store = store();
    let id = store.add_server(stdio_server("Local")).unwrap();

    let first = store.record_snapshot(id, &snapshot_with(false)).unwrap();
    let outcome = store.record_snapshot(id, &snapshot_with(true)).unwrap();

    match &outcome {
        SnapshotOutcome::Changed { previous, diff, .. } => {
            assert_eq!(*previous, first.id());
            assert_eq!(diff.severity(), Some(Severity::Breaking));
            assert_eq!(diff.breaking_items(), vec!["search"]);
        }
        other => panic!("expected Changed, got {other:?}"),
    }
    assert_eq!(store.snapshots(id, 10).unwrap().len(), 2);
}

#[test]
fn a_failed_skills_read_is_not_a_change_and_hides_none() {
    let store = store();
    let id = store.add_server(stdio_server("Local")).unwrap();
    let uri = "skill://review/SKILL.md";
    let with_skills = |digest: Option<&str>| {
        let mut snapshot = snapshot_with(false);
        snapshot.capabilities = json!({"extensions":{"io.modelcontextprotocol/skills":{}}});
        match digest {
            Some(digest) => {
                snapshot.skills = Some(BTreeMap::from([(
                    uri.to_string(),
                    json!({"resources": {uri: {"digest": digest, "size": 1}}}),
                )]));
            }
            None => snapshot.skills_error = Some("boom".into()),
        }
        snapshot
    };
    store.record_snapshot(id, &with_skills(Some("a"))).unwrap();

    let failed = store.record_snapshot(id, &with_skills(None)).unwrap();
    assert!(matches!(failed, SnapshotOutcome::Unchanged { .. }));

    // The tools still count while the skills are unreadable.
    let mut tools_moved = with_skills(None);
    tools_moved.tools = snapshot_with(true).tools;
    let SnapshotOutcome::Changed { diff, .. } = store.record_snapshot(id, &tools_moved).unwrap()
    else {
        panic!("the tool change was not recorded")
    };
    assert_eq!((diff.tools.len(), diff.skills.len()), (1, 0));

    // A change made during the outage is found once the skills read again.
    let mut after = with_skills(Some("b"));
    after.tools = snapshot_with(true).tools;
    let SnapshotOutcome::Changed { diff, .. } = store.record_snapshot(id, &after).unwrap() else {
        panic!("the skill change was not recorded")
    };
    assert_eq!(diff.skills[0].name(), uri);

    // Dropping the extension is a removal, not a failed read.
    let mut dropped = snapshot_with(true);
    dropped.capabilities = json!({});
    let SnapshotOutcome::Changed { diff, .. } = store.record_snapshot(id, &dropped).unwrap() else {
        panic!("the removal was not recorded")
    };
    assert_eq!(diff.severity(), Some(Severity::Breaking));
}

#[test]
fn snapshots_come_back_newest_first_and_deserialize_intact() {
    let store = store();
    let id = store.add_server(stdio_server("Local")).unwrap();
    store.record_snapshot(id, &snapshot_with(false)).unwrap();
    store.record_snapshot(id, &snapshot_with(true)).unwrap();

    let history = store.snapshots(id, 10).unwrap();
    assert_eq!(history.len(), 2);
    assert!(history[0].id > history[1].id);
    // The round trip through JSON must preserve the schema exactly, or diffs
    // against stored history would be nonsense.
    assert_eq!(history[0].snapshot, snapshot_with(true));
    assert_eq!(history[1].snapshot, snapshot_with(false));
}

#[test]
fn snapshots_are_scoped_per_server() {
    let store = store();
    let a = store.add_server(stdio_server("A")).unwrap();
    let b = store.add_server(stdio_server("B")).unwrap();

    store.record_snapshot(a, &snapshot_with(false)).unwrap();
    let outcome = store.record_snapshot(b, &snapshot_with(true)).unwrap();

    // B has its own history, so its first snapshot is a First, not a diff
    // against A's.
    assert!(matches!(outcome, SnapshotOutcome::First { .. }));
}

// ── Named baselines ─────────────────────────────────────────────────────────

#[test]
fn a_snapshot_can_be_pinned_under_a_name_and_unpinned() {
    let store = store();
    let id = store.add_server(stdio_server("Local")).unwrap();
    let first = store.record_snapshot(id, &snapshot_with(false)).unwrap();

    store.set_snapshot_label(first.id(), Some("v1.2")).unwrap();
    assert_eq!(
        store.snapshots(id, 10).unwrap()[0].label.as_deref(),
        Some("v1.2")
    );
    assert_eq!(store.labeled_snapshots(id).unwrap().len(), 1);

    store.set_snapshot_label(first.id(), None).unwrap();
    assert!(store.labeled_snapshots(id).unwrap().is_empty());
}

#[test]
fn a_name_pins_at_most_one_snapshot_per_server() {
    let store = store();
    let a = store.add_server(stdio_server("A")).unwrap();
    let b = store.add_server(stdio_server("B")).unwrap();
    let a_first = store.record_snapshot(a, &snapshot_with(false)).unwrap();
    let a_second = store.record_snapshot(a, &snapshot_with(true)).unwrap();
    let b_first = store.record_snapshot(b, &snapshot_with(false)).unwrap();

    store.set_snapshot_label(a_first.id(), Some("v1")).unwrap();
    assert!(
        store.set_snapshot_label(a_second.id(), Some("v1")).is_err(),
        "the same name on a second snapshot of the same server must refuse"
    );
    // A different server is a different namespace.
    store.set_snapshot_label(b_first.id(), Some("v1")).unwrap();
}

#[test]
fn a_baseline_outlives_the_timeline_window() {
    let store = store();
    let id = store.add_server(stdio_server("Local")).unwrap();
    let pinned = store.record_snapshot(id, &snapshot_with(false)).unwrap();
    store.record_snapshot(id, &snapshot_with(true)).unwrap();
    store.set_snapshot_label(pinned.id(), Some("v1")).unwrap();

    // A window of one no longer includes the pinned row…
    let window = store.snapshots(id, 1).unwrap();
    assert!(window.iter().all(|s| s.id != pinned.id()));
    // …but the baseline is still reachable.
    assert_eq!(
        store.labeled_snapshots(id).unwrap()[0].label.as_deref(),
        Some("v1")
    );
}

// ── Call history ────────────────────────────────────────────────────────────

#[test]
fn calls_round_trip_and_come_back_newest_first() {
    let store = store();
    let id = store.add_server(stdio_server("Local")).unwrap();

    for i in 0..3 {
        store
            .record_call(NewCall {
                server_id: id,
                kind: CallKind::Tool,
                target: format!("tool{i}"),
                request: json!({ "n": i }),
                response: json!({ "ok": true }),
                is_error: false,
                duration_ms: 10 + i,
            })
            .unwrap();
    }

    let calls = store.calls(Some(id), 10).unwrap();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0].target, "tool2");
    assert_eq!(calls[0].request["n"], 2);
    assert_eq!(calls[0].duration_ms, 12);
    assert!(!calls[0].is_error);
}

#[test]
fn calls_can_be_read_across_every_server_or_filtered_to_one() {
    let store = store();
    let a = store.add_server(stdio_server("A")).unwrap();
    let b = store.add_server(stdio_server("B")).unwrap();

    for server_id in [a, b] {
        store
            .record_call(NewCall {
                server_id,
                kind: CallKind::Resource,
                target: "mock://notes".into(),
                request: json!({}),
                response: json!({}),
                is_error: true,
                duration_ms: 5,
            })
            .unwrap();
    }

    assert_eq!(store.calls(None, 10).unwrap().len(), 2);
    assert_eq!(store.calls(Some(a), 10).unwrap().len(), 1);
    assert_eq!(
        store.calls(Some(a), 10).unwrap()[0].kind,
        CallKind::Resource
    );
    assert!(store.calls(Some(a), 10).unwrap()[0].is_error);
}

#[test]
fn the_call_limit_is_honoured() {
    let store = store();
    let id = store.add_server(stdio_server("Local")).unwrap();
    for i in 0..5 {
        store
            .record_call(NewCall {
                server_id: id,
                kind: CallKind::Tool,
                target: format!("t{i}"),
                request: json!({}),
                response: json!({}),
                is_error: false,
                duration_ms: 1,
            })
            .unwrap();
    }
    assert_eq!(store.calls(Some(id), 2).unwrap().len(), 2);
}

// ── Settings ────────────────────────────────────────────────────────────────

#[test]
fn settings_upsert() {
    let store = store();
    assert_eq!(store.setting("resolved_path").unwrap(), None);

    store.set_setting("resolved_path", "/usr/bin:/bin").unwrap();
    assert_eq!(
        store.setting("resolved_path").unwrap().as_deref(),
        Some("/usr/bin:/bin")
    );

    store
        .set_setting("resolved_path", "/opt/homebrew/bin")
        .unwrap();
    assert_eq!(
        store.setting("resolved_path").unwrap().as_deref(),
        Some("/opt/homebrew/bin")
    );
}

// ── Collections ─────────────────────────────────────────────────────────────

#[test]
fn collections_round_trip_and_hold_their_steps_in_order() {
    let store = store();
    let id = store.add_server(stdio_server("Local")).unwrap();
    let collection = store.create_collection(id, "Smoke test").unwrap();

    for target in ["first", "second", "third"] {
        store
            .add_step(
                collection,
                CallKind::Tool,
                target,
                &json!({ "arg": target }),
            )
            .unwrap();
    }

    let collections = store.collections(id).unwrap();
    assert_eq!(collections.len(), 1);
    assert_eq!(collections[0].name, "Smoke test");

    let steps = store.steps(collection).unwrap();
    let targets: Vec<&str> = steps.iter().map(|s| s.target.as_str()).collect();
    assert_eq!(targets, ["first", "second", "third"]);
    assert_eq!(steps[1].request["arg"], "second");
    assert_eq!(steps[0].kind, CallKind::Tool);
}

#[test]
fn deleting_a_middle_step_leaves_the_rest_in_order() {
    // Ordering is sparse, so a gap must not disturb what remains.
    let store = store();
    let id = store.add_server(stdio_server("Local")).unwrap();
    let collection = store.create_collection(id, "Smoke").unwrap();

    let mut ids = Vec::new();
    for target in ["a", "b", "c"] {
        ids.push(
            store
                .add_step(collection, CallKind::Tool, target, &json!({}))
                .unwrap(),
        );
    }
    store.delete_step(ids[1]).unwrap();

    let targets: Vec<String> = store
        .steps(collection)
        .unwrap()
        .into_iter()
        .map(|s| s.target)
        .collect();
    assert_eq!(targets, ["a", "c"]);

    // And a later append still lands at the end rather than reusing the gap.
    store
        .add_step(collection, CallKind::Tool, "d", &json!({}))
        .unwrap();
    let targets: Vec<String> = store
        .steps(collection)
        .unwrap()
        .into_iter()
        .map(|s| s.target)
        .collect();
    assert_eq!(targets, ["a", "c", "d"]);
}

#[test]
fn collections_are_scoped_per_server() {
    let store = store();
    let a = store.add_server(stdio_server("A")).unwrap();
    let b = store.add_server(stdio_server("B")).unwrap();
    store.create_collection(a, "For A").unwrap();

    assert_eq!(store.collections(a).unwrap().len(), 1);
    assert!(store.collections(b).unwrap().is_empty());
}

#[test]
fn deleting_a_collection_takes_its_steps_with_it() {
    let store = store();
    let id = store.add_server(stdio_server("Local")).unwrap();
    let collection = store.create_collection(id, "Smoke").unwrap();
    store
        .add_step(collection, CallKind::Tool, "echo", &json!({}))
        .unwrap();

    store.delete_collection(collection).unwrap();
    assert!(store.steps(collection).unwrap().is_empty());
}

#[test]
fn deleting_a_server_takes_its_collections_with_it() {
    let store = store();
    let id = store.add_server(stdio_server("Local")).unwrap();
    let collection = store.create_collection(id, "Smoke").unwrap();
    store
        .add_step(collection, CallKind::Tool, "echo", &json!({}))
        .unwrap();

    store.delete_server(id).unwrap();

    assert!(store.collections(id).unwrap().is_empty());
    assert!(
        store.steps(collection).unwrap().is_empty(),
        "the cascade has to reach two levels down"
    );
}

#[test]
fn a_collection_can_be_renamed() {
    let store = store();
    let id = store.add_server(stdio_server("Local")).unwrap();
    let collection = store.create_collection(id, "Old").unwrap();
    store.rename_collection(collection, "New").unwrap();
    assert_eq!(store.collections(id).unwrap()[0].name, "New");
}

#[test]
fn a_grouped_row_keeps_its_own_history() {
    // A site's MCP endpoint and its WebMCP page are one product in the sidebar
    // and two contracts underneath. Grouping must not touch the second half:
    // one digest stream fed two different contracts would read as a wholesale
    // replacement on every scan.
    let store = Store::open_in_memory().unwrap();
    let endpoint = store.add_server(stdio_server("SeggWat")).unwrap();
    let page = store
        .add_server(NewServer {
            name: "SeggWat".into(),
            transport_kind: TransportKind::WebMcp,
            config: json!({ "url": "https://seggwat.com" }),
            group_id: Some(endpoint),
        })
        .unwrap();

    store
        .record_snapshot(endpoint, &snapshot_with(false))
        .unwrap();
    store.record_snapshot(page, &snapshot_with(true)).unwrap();

    // Neither row sees the other's contract, so neither reports a change.
    assert!(matches!(
        store
            .record_snapshot(endpoint, &snapshot_with(false))
            .unwrap(),
        SnapshotOutcome::Unchanged { .. }
    ));
    assert!(matches!(
        store.record_snapshot(page, &snapshot_with(true)).unwrap(),
        SnapshotOutcome::Unchanged { .. }
    ));

    let rows = store.list_servers().unwrap();
    let page_row = rows.iter().find(|r| r.id == page).unwrap();
    assert_eq!(page_row.group_id, Some(endpoint));
}

#[test]
fn deleting_the_endpoint_frees_the_page_rather_than_taking_it() {
    let store = Store::open_in_memory().unwrap();
    let endpoint = store.add_server(stdio_server("SeggWat")).unwrap();
    let page = store
        .add_server(NewServer {
            name: "SeggWat".into(),
            transport_kind: TransportKind::WebMcp,
            config: json!({ "url": "https://seggwat.com" }),
            group_id: Some(endpoint),
        })
        .unwrap();
    store.record_snapshot(page, &snapshot_with(true)).unwrap();

    store.delete_server(endpoint).unwrap();

    // The page survives, ungrouped, with its history intact.
    let page_row = store.get_server(page).unwrap();
    assert_eq!(page_row.group_id, None);
    assert_eq!(store.snapshots(page, 10).unwrap().len(), 1);
}

#[test]
fn a_row_cannot_be_its_own_group() {
    let store = Store::open_in_memory().unwrap();
    let id = store.add_server(stdio_server("Alone")).unwrap();

    store
        .update_server(id, "Alone", &json!({ "command": "x" }), Some(id))
        .unwrap();

    assert_eq!(store.get_server(id).unwrap().group_id, None);
}

#[test]
fn deleting_a_server_takes_its_settings_with_it() {
    // Rowids are reused. A setting left behind would be read by whichever
    // server next takes this id, as though it were about that one.
    let store = Store::open_in_memory().unwrap();
    let id = store.add_server(stdio_server("Gone")).unwrap();
    let key = Store::server_setting_key(id, "session");
    store.set_setting(&key, "{}").unwrap();

    store.delete_server(id).unwrap();

    assert_eq!(store.setting(&key).unwrap(), None);
}

#[test]
fn deleting_one_server_leaves_another_servers_settings_alone() {
    let store = Store::open_in_memory().unwrap();
    let doomed = store.add_server(stdio_server("Doomed")).unwrap();
    let keeper = store.add_server(stdio_server("Keeper")).unwrap();
    let kept = Store::server_setting_key(keeper, "session");
    store
        .set_setting(&Store::server_setting_key(doomed, "session"), "{}")
        .unwrap();
    store.set_setting(&kept, "keep me").unwrap();

    store.delete_server(doomed).unwrap();

    assert_eq!(store.setting(&kept).unwrap().as_deref(), Some("keep me"));
}
