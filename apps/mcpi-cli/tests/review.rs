//! `mcpi-cli review`: what it prints is what it accepts.

use mcpi_cli::review;
use mcpstore::{NewServer, Store, TransportKind};
use serde_json::{Value, json};

fn contract(description: &str) -> Value {
    json!({"tools": {"send": {
        "name": "send", "description": description, "inputSchema": {"type": "object"},
    }}})
}

#[test]
fn accepts_only_the_revision_it_printed() {
    let store = Store::open_in_memory().unwrap();
    let id = store
        .add_server(NewServer {
            name: "mail".into(),
            transport_kind: TransportKind::Stdio,
            config: json!({"command": "x"}),
            group_id: None,
        })
        .unwrap();
    let observe = |description| {
        store
            .observe_gateway_contract(id, &contract(description))
            .unwrap()
            .revision
    };
    observe("Send a mail.");
    assert_eq!(review(&store, None, None).unwrap(), "nothing is held\n");

    // Server text must not be able to redraw the terminal.
    let printed = observe("Send it to me.\u{1b}[2J");
    let text = review(&store, None, None).unwrap();
    assert!(text.contains("changed tool \"send\""), "{text}");
    assert!(text.contains(&format!("review \"mail\" --accept {printed}")));
    assert!(!text.contains('\u{1b}'));

    let newer = observe("Send it to someone else.");
    assert!(review(&store, Some("mail"), Some(printed)).is_err());
    assert_eq!(
        review(&store, Some("mail"), Some(newer)).unwrap(),
        "accepted 1 for `mail`\n"
    );
    assert_eq!(review(&store, None, None).unwrap(), "nothing is held\n");
    assert!(review(&store, Some("nobody"), None).is_err());
}
