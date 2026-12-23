//! Gateway home: lifecycle, saved servers, and agent connection setup.

use dioxus::prelude::*;
use dioxus_free_icons::{
    Icon,
    icons::ld_icons::{LdFolderInput, LdRadio},
};
use mcpgateway::holds::{Hold, HoldKind, Review};
use mcpgateway::{Phase, ServerState};
use mcpstore::{ServerId, ServerRow, TransportKind};

use super::diff::Item;
use crate::gateway::{GatewayState, Page};
use crate::state::{AppState, Conn, Notice, ServerDraft};

#[component]
pub fn GatewayHome() -> Element {
    let app = use_context::<AppState>();
    let mut gateway = use_context::<GatewayState>();
    let status = gateway.status.read().clone();
    let active = status.active();
    let running = status.phase == Phase::Running;
    let rows = app.servers.read().clone();
    let dialable = rows
        .iter()
        .filter(|r| r.gateway_enabled && r.transport_kind != TransportKind::WebMcp)
        .count();
    let connected = status
        .servers
        .iter()
        .filter(|s| matches!(s.state, ServerState::Connected { .. }))
        .count();
    let (label, dot) = match status.phase {
        Phase::Stopped => ("Stopped", "bg-base-content/30"),
        Phase::Starting => ("Starting…", "bg-warning animate-pulse"),
        Phase::Running => ("Running", "bg-success"),
        Phase::Stopping => ("Stopping…", "bg-warning animate-pulse"),
        Phase::Failed => ("Could not start", "bg-error"),
    };
    let endpoint = status
        .address
        .map(|a| format!("http://{a}/mcp"))
        .unwrap_or_else(|| format!("http://127.0.0.1:{}/mcp", gateway.port.read()));
    let valid_port = gateway
        .port
        .read()
        .parse::<u16>()
        .is_ok_and(|port| port > 0);
    let error = gateway.error.read().clone().or(status.error.clone());

    rsx! {
        main { class: "flex-1 min-w-0 scroll-pane",
            div { class: "mx-auto max-w-5xl px-6 py-8 lg:px-10 space-y-8",
                header { class: "flex flex-wrap items-center justify-between gap-4",
                    div {
                        h1 { class: "text-2xl font-semibold tracking-tight", "Local gateway" }
                        p { class: "mt-2 text-sm text-base-content/50", "Keep mcpi open while your agents use the gateway." }
                    }
                    if active {
                        button {
                            class: "btn btn-sm btn-outline",
                            disabled: status.phase == Phase::Stopping,
                            onclick: move |_| gateway.stop(),
                            if status.phase == Phase::Starting { "Cancel startup" }
                            else if status.phase == Phase::Stopping { "Stopping…" }
                            else { "Stop gateway" }
                        }
                    } else {
                        button {
                            class: "btn btn-sm btn-primary",
                            disabled: dialable == 0 || *gateway.loading_key.read(),
                            onclick: move |_| gateway.start(app),
                            Icon { icon: LdRadio, width: 15, height: 15 }
                            "Start gateway"
                        }
                    }
                }

                section { class: "rounded-box border border-base-300 bg-base-200/40",
                    div { class: "flex flex-wrap items-center gap-x-6 gap-y-2 px-5 py-4 border-b border-base-300",
                        div { class: "flex items-center gap-2 text-sm font-medium", role: "status",
                            span { class: "size-2 rounded-full {dot}" }
                            "{label}"
                        }
                        if running {
                            span { class: "text-xs text-base-content/50", "{connected} of {dialable} servers · {status.tools} tools" }
                        } else {
                            span { class: "text-xs text-base-content/50", "This Mac only" }
                        }
                    }
                    div { class: "flex items-center gap-3 px-5 py-4",
                        code { class: "flex-1 min-w-0 break-all text-sm", "{endpoint}" }
                        CopyButton { text: endpoint.clone(), label: "Copy URL", disabled: !valid_port }
                    }
                }

                if let Some(error) = error {
                    p { class: "text-sm text-error selectable", role: "alert", "{error}" }
                }


                section {
                    header { class: "flex flex-wrap items-center gap-3 mb-3",
                        h2 { class: "text-sm font-semibold flex-1", "Servers" }
                        button { class: "btn btn-ghost btn-xs",
                            onclick: move |_| { let mut open = app.import_open; open.set(true); },
                            Icon { icon: LdFolderInput, width: 13, height: 13 }
                            "Import"
                        }
                        button { class: "btn btn-sm",
                            onclick: move |_| app.open_draft(ServerDraft::default()),
                            oxidt_icons::Icon { name: "add", size: 14 }
                            "Add server"
                        }
                    }
                    div { class: "rounded-box border border-base-300 overflow-hidden divide-y divide-base-300",
                        if rows.is_empty() {
                            div { class: "flex items-center gap-4 px-5 py-8",
                                oxidt_icons::Icon { name: "server", size: 24, class: "text-base-content/30" }
                                div {
                                    p { class: "text-sm", "Add your first MCP server" }
                                    p { class: "text-xs mt-1 text-base-content/50", "Use a remote URL, a local command, or import your existing configuration." }
                                }
                            }
                        }
                        for row in rows {
                            GatewayServer { key: "{row.id}", row }
                        }
                    }
                    if dialable == 0 && !app.servers.read().is_empty() {
                        p { class: "text-xs text-base-content/50 mt-2", "Enable a local or remote MCP server to route its tools. WebMCP pages are available in the inspector." }
                    }
                    if running {
                        p { class: "text-xs text-base-content/50 mt-2", "Changes apply to the running gateway." }
                    }
                }

                div { class: "grid grid-cols-1 xl:grid-cols-2 gap-8",
                    section { class: "min-w-0",
                        h2 { class: "text-sm font-semibold mb-4", "Connect your agent" }
                        ClientSetup { endpoint, disabled: !valid_port }
                    }
                    section {
                        h2 { class: "text-sm font-semibold mb-4", "Gateway settings" }
                        div { class: "space-y-4",
                            label { class: "block",
                                span { class: "block text-xs text-base-content/65 mb-1.5", "TypeSafe API key (optional)" }
                                input {
                                    r#type: "password", autocomplete: "off",
                                    class: "input input-sm w-full font-mono",
                                    placeholder: "Paste your API key",
                                    disabled: active || *gateway.loading_key.read(),
                                    value: "{gateway.api_key}",
                                    oninput: move |e| { gateway.api_key.set(e.value()); gateway.key_changed.set(true); },
                                }
                            }
                            p { class: "text-xs leading-relaxed text-base-content/45",
                                if gateway.api_key.read().trim().is_empty() {
                                    "Without a key, tool search matches keywords on this Mac and sends nothing to TypeSafe. Add a key to search by meaning."
                                } else {
                                    "Tool search sends requests and tool descriptions to TypeSafe. A new key is saved in Keychain when you start. Clear it to search by keyword."
                                }
                            }
                            label { class: "flex items-center justify-between gap-3",
                                span { class: "text-xs text-base-content/65", "Local port" }
                                input {
                                    r#type: "number", min: "1", max: "65535",
                                    class: "input input-sm w-28 font-mono",
                                    value: "{gateway.port}", disabled: active,
                                    oninput: move |e| gateway.port.set(e.value()),
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn GatewayServer(row: ServerRow) -> Element {
    let app = use_context::<AppState>();
    let gateway = use_context::<GatewayState>();
    let status = gateway.status.read();
    let report = status.servers.iter().find(|r| r.id == row.id);
    let id = row.id;
    let held = report.map_or(0, |r| r.held);
    let mut reviewing = use_signal(|| false);
    let inspect_conn = app.conn(id);
    let (message, color) = if row.transport_kind == TransportKind::WebMcp {
        ("Inspector only".to_string(), "text-base-content/40")
    } else if !row.gateway_enabled {
        ("Disabled in gateway".into(), "text-base-content/40")
    } else if matches!(inspect_conn, Conn::Authorizing) {
        ("Waiting for sign-in…".into(), "text-info")
    } else if status.phase == Phase::Stopped {
        ("Stopped".into(), "text-base-content/40")
    } else {
        match report.map(|r| &r.state) {
            Some(ServerState::Connected { tools }) if status.phase == Phase::Running => {
                (format!("{tools} tools"), "text-success")
            }
            Some(ServerState::NeedsAuth) if matches!(inspect_conn, Conn::Connected(_)) => {
                ("Signing in…".into(), "text-info")
            }
            Some(ServerState::NeedsAuth) if matches!(inspect_conn, Conn::Failed(_)) => {
                let Conn::Failed(error) = &inspect_conn else {
                    unreachable!()
                };
                (error.clone(), "text-error")
            }
            Some(ServerState::NeedsAuth) => ("Sign-in required".into(), "text-warning"),
            Some(ServerState::Failed(e)) => (e.clone(), "text-error"),
            Some(ServerState::Reconnecting {
                attempt,
                retry_in_secs,
                error,
            }) => (
                if *retry_in_secs == 0 {
                    format!("Reconnecting · attempt {attempt} · {error}")
                } else {
                    format!("Retrying in {retry_in_secs}s · {error}")
                },
                "text-warning",
            ),
            Some(ServerState::Connecting) => ("Connecting…".into(), "text-base-content/50"),
            _ if status.phase == Phase::Starting => ("Connecting…".into(), "text-base-content/50"),
            _ if status.phase == Phase::Stopping => {
                ("Disconnecting…".into(), "text-base-content/50")
            }
            _ => (
                "Start the gateway to connect".into(),
                "text-base-content/40",
            ),
        }
    };
    let needs_auth = row.gateway_enabled
        && report.is_some_and(|r| r.state == ServerState::NeedsAuth)
        && !matches!(inspect_conn, Conn::Authorizing | Conn::Connected(_));
    let kind = match row.transport_kind {
        TransportKind::Http => "HTTP",
        TransportKind::Stdio => "STDIO",
        TransportKind::WebMcp => "WEBMCP",
    };

    rsx! {
        div { class: "flex flex-wrap items-center gap-3 px-4 py-3",
            if row.transport_kind != TransportKind::WebMcp {
                input { r#type: "checkbox", class: "toggle toggle-xs", checked: row.gateway_enabled,
                    "aria-label": "Enable {row.name} in gateway",
                    disabled: matches!(inspect_conn, Conn::Connecting | Conn::Authorizing) && !gateway.inspecting.read().contains(&id),
                    onchange: move |e| gateway.set_enabled(app, id, e.checked()),
                }
            }
            oxidt_icons::Icon { name: "server", size: 16, class: "text-base-content/35 shrink-0" }
            div { class: "flex-1 min-w-40",
                div { class: "flex items-center gap-2",
                    span { class: "text-sm font-medium", "{row.name}" }
                    span { class: "text-[10px] font-mono text-base-content/35", "{kind}" }
                }
                p { class: "text-xs mt-1 break-words selectable {color}", "{message}" }
            }
            if needs_auth {
                button { class: "btn btn-xs btn-outline", onclick: move |_| app.sign_in(id), "Sign in" }
            }
            if row.transport_kind != TransportKind::WebMcp {
                button {
                    class: if held > 0 { "btn btn-xs btn-warning" } else { "btn btn-xs btn-ghost" },
                    "aria-expanded": "{reviewing}",
                    onclick: move |_| reviewing.toggle(),
                    if held > 0 { "Review {held}" } else { "Holds" }
                }
            }
            if row.gateway_enabled && status.phase == Phase::Running && !needs_auth {
                button { class: "btn btn-xs btn-ghost", onclick: move |_| gateway.retry(id), "Reconnect" }
            }
            button { class: "btn btn-xs btn-ghost", onclick: { let row = row.clone(); move |_| app.open_draft(ServerDraft::from_row(&row)) }, "Configure" }
            button { class: "btn btn-xs btn-ghost text-base-content/50",
                onclick: move |_| {
                    let mut page = app.page;
                    page.set(Page::Inspector);
                    app.select_server(id);
                    if !matches!(app.conn(id), Conn::Connected(_) | Conn::Connecting | Conn::Authorizing) { app.connect(id); }
                },
                "Inspect"
                oxidt_icons::Icon { name: "relation", size: 12 }
            }
            if reviewing() {
                // Keyed on the count, so a change that arrives while this is open is read again.
                HoldReview { key: "{held}", id, hold: row.gateway_hold }
            }
        }
    }
}

/// What agents do not get to use until the user has read it.
#[component]
fn HoldReview(id: ServerId, hold: bool) -> Element {
    let app = use_context::<AppState>();
    let gateway = use_context::<GatewayState>();
    let mut review = use_signal(|| gateway.review(id));
    let accept = use_callback(move |holds: Vec<Hold>| {
        gateway.accept(app, id, review.peek().as_ref(), &holds);
        review.set(gateway.review(id));
    });
    let holds = review
        .read()
        .as_ref()
        .map(Review::holds)
        .unwrap_or_default();
    rsx! {
        div { class: "basis-full min-w-0 space-y-3 pt-2",
            div { class: "flex flex-wrap items-center gap-3",
                label { class: "flex flex-1 items-center gap-2 text-xs text-base-content/65",
                    input { r#type: "checkbox", class: "toggle toggle-xs", checked: hold,
                        onchange: move |e| {
                            gateway.set_hold(app, id, e.checked());
                            review.set(gateway.review(id));
                        },
                    }
                    "Hold new and changed tools, skills and instructions until I accept them"
                }
                if holds.len() > 1 {
                    button { class: "btn btn-xs btn-outline",
                        onclick: { let holds = holds.clone(); move |_| accept(holds.clone()) },
                        "Accept all {holds.len()}"
                    }
                }
            }
            if holds.is_empty() {
                p { class: "text-xs text-base-content/45", "Nothing is waiting for you." }
            }
            for held in holds {
                div { key: "{held.id}", class: "space-y-1.5",
                    div { class: "flex items-center gap-3",
                        p { class: "flex-1 text-xs text-base-content/65", "{hold_message(&held)}" }
                        button { class: "btn btn-xs btn-outline",
                            onclick: { let held = held.clone(); move |_| accept(vec![held.clone()]) },
                            "Accept"
                        }
                    }
                    Item { change: held.change.clone() }
                    if held.is_new() {
                        pre { class: "code-block whitespace-pre-wrap break-all max-h-64 overflow-y-auto selectable",
                            {serde_json::to_string_pretty(&held.current).unwrap_or_default()}
                        }
                    }
                }
            }
        }
    }
}

fn hold_message(hold: &Hold) -> &'static str {
    match (hold.kind, hold.is_new()) {
        (HoldKind::Tool, true) => "New tool. Agents cannot see it yet.",
        (HoldKind::Tool, false) => {
            "Changed tool. Agents see the version you accepted and cannot call it."
        }
        (HoldKind::Skill, true) => "New skill. Agents cannot see it yet.",
        (HoldKind::Skill, false) => "Changed skill. Agents cannot read it.",
        (HoldKind::Instructions, true) => "New server instructions. Agents do not get them yet.",
        (HoldKind::Instructions, false) => {
            "Changed server instructions. Agents get the version you accepted."
        }
    }
}

#[component]
fn ClientSetup(endpoint: String, disabled: bool) -> Element {
    let mut client = use_signal(|| "Claude Code".to_string());
    let (hint, text) = if *client.read() == "Cursor" {
        (
            "Merge into ~/.cursor/mcp.json",
            serde_json::to_string_pretty(
                &serde_json::json!({"mcpServers": {"mcpi": {"url": endpoint}}}),
            )
            .unwrap(),
        )
    } else {
        (
            "Run in your terminal",
            format!("claude mcp add --transport http mcpi {endpoint}"),
        )
    };
    rsx! {
        div { class: "flex items-center justify-between gap-3 mb-3",
            select { class: "select select-sm w-40", "aria-label": "Agent", value: "{client}", onchange: move |e| client.set(e.value()),
                option { "Claude Code" }
                option { "Cursor" }
            }
            CopyButton { text: text.clone(), label: "Copy config", disabled }
        }
        p { class: "text-xs text-base-content/45 mb-2", "{hint}" }
        pre { class: "code-block whitespace-pre-wrap break-all", "{text}" }
    }
}

#[component]
fn CopyButton(text: String, label: &'static str, #[props(default)] disabled: bool) -> Element {
    let app = use_context::<AppState>();
    rsx! {
        button { class: "btn btn-ghost btn-xs shrink-0", disabled,
            onclick: move |_| {
                let result = arboard::Clipboard::new().and_then(|mut c| c.set_text(text.clone()));
                let mut notice = app.notice;
                notice.set(Some(match result {
                    Ok(()) => Notice::info("Copied to clipboard"),
                    Err(e) => Notice::error(format!("Could not copy: {e}")),
                }));
            },
            oxidt_icons::Icon { name: "copy", size: 12 }
            "{label}"
        }
    }
}
