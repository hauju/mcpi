//! Desktop gateway state. IO stays on Tokio; signals stay on Dioxus's scheduler.

use std::collections::HashSet;
use std::sync::Arc;

use crate::state::{AppState, Conn, Connected, ContractStatus, Live, Notice};
use dioxus::prelude::*;
use mcpgateway::holds::{Hold, Review};
use mcpgateway::{Phase, Service, Status};
use mcpstore::{ServerId, SnapshotOutcome, Store, TransportKind};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Gateway,
    Inspector,
}

#[derive(Serialize, Deserialize)]
struct Settings {
    port: u16,
}

impl Default for Settings {
    fn default() -> Self {
        Self { port: 8080 }
    }
}

fn settings_path() -> std::path::PathBuf {
    mcpstore::default_path().with_file_name("gateway.json")
}

fn key_entry() -> Result<keyring::Entry, String> {
    keyring::Entry::new("mcpi-gateway", "typesafe-api-key").map_err(|e| e.to_string())
}

fn load_key() -> Result<String, String> {
    if let Some(key) = std::env::var("TYPESAFE_API_KEY")
        .ok()
        .or_else(|| mcpgateway::library::dotenv_value("TYPESAFE_API_KEY"))
        .filter(|key| !key.trim().is_empty())
    {
        return Ok(key);
    }
    match key_entry()?.get_password() {
        Ok(key) => Ok(key),
        Err(keyring::Error::NoEntry) => Ok(String::new()),
        Err(e) => Err(format!(
            "Could not read your TypeSafe key from Keychain: {e}"
        )),
    }
}

#[derive(Clone, Copy)]
pub struct GatewayState {
    store: Signal<Arc<Store>>,
    pub status: Signal<Status>,
    pub service: Signal<Option<Arc<Service>>>,
    pub port: Signal<String>,
    pub api_key: Signal<String>,
    pub key_changed: Signal<bool>,
    pub loading_key: Signal<bool>,
    pub error: Signal<Option<String>>,
    pub inspecting: Signal<HashSet<ServerId>>,
}

impl GatewayState {
    pub fn new(store: Arc<Store>) -> Self {
        let settings = std::fs::read_to_string(settings_path())
            .ok()
            .and_then(|s| serde_json::from_str::<Settings>(&s).ok())
            .unwrap_or_default();
        Self {
            store: Signal::new(store),
            status: Signal::new(Status::default()),
            service: Signal::new(None),
            port: Signal::new(settings.port.to_string()),
            api_key: Signal::new(String::new()),
            key_changed: Signal::new(false),
            loading_key: Signal::new(true),
            error: Signal::new(None),
            inspecting: Signal::new(HashSet::new()),
        }
    }

    pub fn load(mut self) {
        spawn(async move {
            match tokio::task::spawn_blocking(load_key).await {
                Ok(Ok(key)) => self.api_key.set(key),
                Ok(Err(e)) => self.error.set(Some(e)),
                Err(e) => self.error.set(Some(e.to_string())),
            }
            self.loading_key.set(false);
        });
    }

    pub fn start(mut self, app: AppState) {
        if self.status.peek().active() || *self.loading_key.peek() {
            return;
        }
        let port = match self.port.peek().parse::<u16>() {
            Ok(port) if port > 0 => port,
            _ => {
                return self
                    .error
                    .set(Some("Enter a port between 1 and 65535.".into()));
            }
        };
        let api_key = self.api_key.peek().trim().to_string();
        let save_key = *self.key_changed.peek();
        let store = self.store.peek().clone();
        self.error.set(None);
        if app
            .conns
            .peek()
            .values()
            .any(|c| matches!(c, Conn::Connecting | Conn::Authorizing))
        {
            return self.error.set(Some(
                "Wait for the inspector connection to finish, then start the gateway.".into(),
            ));
        }
        self.status.set(Status {
            phase: Phase::Starting,
            ..Default::default()
        });
        spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                if save_key {
                    let entry = key_entry()?;
                    if api_key.is_empty() {
                        match entry.delete_credential() {
                            Ok(()) | Err(keyring::Error::NoEntry) => {}
                            Err(e) => {
                                return Err(format!(
                                    "Could not remove your key from Keychain: {e}"
                                ));
                            }
                        }
                    } else {
                        entry
                            .set_password(&api_key)
                            .map_err(|e| format!("Could not save your key in Keychain: {e}"))?;
                    }
                }
                let path = settings_path();
                std::fs::write(
                    path,
                    serde_json::to_string(&Settings { port }).map_err(|e| e.to_string())?,
                )
                .map_err(|e| format!("Could not save gateway settings: {e}"))?;
                Ok::<_, String>(api_key)
            })
            .await;
            let api_key = match result {
                Ok(Ok(key)) => key,
                result => {
                    let message = match result {
                        Ok(Err(e)) => e,
                        Err(e) => e.to_string(),
                        _ => unreachable!(),
                    };
                    self.status.set(Status {
                        phase: Phase::Failed,
                        error: Some(message),
                        ..Default::default()
                    });
                    return;
                }
            };
            // Stop/close can arrive while Keychain is asking for access.
            if self.status.peek().phase != Phase::Starting {
                self.status.set(Status::default());
                return;
            }
            // Transfer ownership before the gateway dials: local servers must
            // never be spawned once for inspection and again for routing.
            let ids: Vec<_> = app
                .servers
                .peek()
                .iter()
                .filter(|r| r.gateway_enabled && r.transport_kind != TransportKind::WebMcp)
                .map(|r| r.id)
                .collect();
            let mut handles = Vec::new();
            for id in ids {
                if let Some(handle) = app.conn(id).connected().and_then(|c| c.session().cloned()) {
                    handles.push(handle);
                    self.inspecting.write().insert(id);
                    app.set_conn(id, Conn::Connecting);
                }
            }
            let _ = tokio::spawn(async move {
                for handle in handles {
                    let _ = handle.shutdown().await;
                }
            })
            .await;
            if self.status.peek().phase != Phase::Starting {
                self.status.set(Status::default());
                app.sync_gateway_inspections();
                return;
            }
            self.key_changed.set(false);
            let service = Arc::new(Service::start(
                store,
                mcpgateway::Options {
                    bind: ([127, 0, 0, 1], port).into(),
                    api_key: Some(api_key),
                    log: mcpgateway::library::default_log_path(&mcpstore::default_path()),
                },
            ));
            let mut receiver = service.subscribe();
            self.service.set(Some(service));
            loop {
                let status = receiver.borrow_and_update().clone();
                let active = status.active();
                self.status.set(status);
                app.sync_gateway_inspections();
                if !active {
                    break;
                }
                let (result, returned) = tokio::spawn(async move {
                    let result = receiver.changed().await;
                    (result, receiver)
                })
                .await
                .expect("gateway status watcher");
                receiver = returned;
                if result.is_err() {
                    self.status.set(Status {
                        phase: Phase::Failed,
                        error: Some("The gateway stopped unexpectedly. Start it again.".into()),
                        ..Default::default()
                    });
                    break;
                }
            }
            self.service.set(None);
            app.sync_gateway_inspections();
        });
    }

    pub fn stop(mut self) {
        if let Some(service) = self.service.peek().as_ref() {
            service.stop();
        }
        if self.status.peek().active() {
            self.status.write().phase = Phase::Stopping;
        }
    }
}

impl GatewayState {
    pub fn set_enabled(mut self, app: AppState, id: ServerId, enabled: bool) {
        if matches!(app.conn(id), Conn::Connecting | Conn::Authorizing)
            && !self.inspecting.peek().contains(&id)
        {
            self.error.set(Some(
                "Wait for this server's inspector connection to finish before enabling it.".into(),
            ));
            return;
        }
        self.error.set(None);
        // Deactivate a standalone inspector session before enabling gateway ownership.
        let handle = if enabled && self.status.peek().active() {
            app.conn(id).connected().and_then(|c| c.session().cloned())
        } else {
            None
        };
        if handle.is_some() {
            app.set_conn(id, Conn::Connecting);
        }
        spawn(async move {
            if let Some(handle) = handle {
                let _ = tokio::spawn(async move { handle.shutdown().await }).await;
                self.inspecting.write().insert(id);
            }
            if let Err(e) = self.store.peek().set_gateway_enabled(id, enabled) {
                self.error.set(Some(e.to_string()));
            }
            app.reload_servers();
            app.sync_gateway_inspections();
        });
    }

    pub fn review(mut self, id: ServerId) -> Option<Review> {
        match Review::load(&self.store.peek(), id) {
            Ok(review) => review,
            Err(e) => {
                self.error
                    .set(Some(format!("Could not read what is held: {e}")));
                None
            }
        }
    }

    /// Accept `holds` as `review` showed them. The running gateway notices by itself.
    pub fn accept(self, app: AppState, id: ServerId, review: Option<&Review>, holds: &[Hold]) {
        let Some(review) = review else { return };
        let mut notice = app.notice;
        match review.accept(&self.store.peek(), id, holds) {
            Ok(true) => {}
            Ok(false) => notice.set(Some(Notice::error(
                "The server changed again. Read the new version, then accept it.",
            ))),
            Err(e) => notice.set(Some(Notice::error(format!("Could not accept: {e}")))),
        }
    }

    pub fn set_hold(mut self, app: AppState, id: ServerId, hold: bool) {
        if let Err(e) = self.store.peek().set_gateway_hold(id, hold) {
            self.error.set(Some(e.to_string()));
        }
        app.reload_servers();
    }

    pub fn retry(self, id: ServerId) {
        if let Some(service) = self.service.peek().as_ref() {
            service.reconnect(id);
        }
    }
}

impl AppState {
    /// True if the gateway owns this server, including while it is connecting.
    pub fn gateway_owns(&self, id: ServerId) -> bool {
        self.gateway.status.peek().active()
            && (self.servers.peek().iter().any(|r| {
                r.id == id && r.gateway_enabled && r.transport_kind != TransportKind::WebMcp
            }) || self
                .gateway
                .service
                .peek()
                .as_ref()
                .is_some_and(|service| service.session(id).is_some()))
    }

    pub fn inspect_gateway(&self, id: ServerId) -> bool {
        if !self.gateway_owns(id) {
            return false;
        }
        let mut inspecting = self.gateway.inspecting;
        let attached = inspecting.write().insert(id);
        self.sync_gateway_inspections();
        if attached && self.conn(id).connected().is_some() {
            // The gateway may have been open for hours before inspection.
            self.refresh_contract(id);
        }
        true
    }

    pub fn sync_gateway_inspections(&self) {
        let gateway = self.gateway;
        let ids: Vec<_> = gateway.inspecting.peek().iter().copied().collect();
        let service = gateway.service.peek().clone();
        for id in ids {
            if matches!(self.conn(id), Conn::Authorizing) {
                continue;
            }
            if !self.gateway_owns(id) {
                let mut inspecting = gateway.inspecting;
                inspecting.write().remove(&id);
                if self.servers.peek().iter().any(|row| row.id == id) {
                    self.set_conn(id, Conn::Disconnected);
                } else {
                    let mut conns = self.conns;
                    conns.write().remove(&id);
                }
                continue;
            }
            let session = service.as_ref().and_then(|s| s.session(id));
            if let Some(session) = session {
                if self
                    .conn(id)
                    .connected()
                    .and_then(|c| c.session())
                    .is_some_and(|h| h.same_session(&session.handle))
                {
                    continue;
                }
                let status = match &session.outcome {
                    Some(SnapshotOutcome::First { .. }) | None => ContractStatus::First,
                    Some(SnapshotOutcome::Unchanged { .. }) => ContractStatus::Unchanged,
                    Some(SnapshotOutcome::Changed { diff, .. }) => {
                        ContractStatus::Changed(diff.clone())
                    }
                };
                let events = session.handle.events();
                let handle = session.handle.clone();
                self.reset_console(id, &[]);
                self.set_conn(
                    id,
                    Conn::Connected(Box::new(Connected {
                        source: Live::Session(session.handle),
                        snapshot: session.snapshot,
                        instructions: session.instructions,
                        status,
                    })),
                );
                self.reload_snapshots();
                self.watch_contract(id, handle, events);
            } else {
                let report = gateway
                    .status
                    .peek()
                    .servers
                    .iter()
                    .find(|r| r.id == id)
                    .cloned();
                let conn = match report.map(|r| r.state) {
                    Some(mcpgateway::ServerState::NeedsAuth) => Conn::NeedsAuth { challenge: None },
                    Some(mcpgateway::ServerState::Reconnecting { error, .. }) => {
                        Conn::Failed(format!("{error} Gateway is reconnecting."))
                    }
                    Some(mcpgateway::ServerState::Failed(error)) => Conn::Failed(error),
                    _ => Conn::Connecting,
                };
                self.set_conn(id, conn);
            }
        }
    }

    pub fn reconnect(&self, id: ServerId) {
        if self.gateway_owns(id) {
            self.gateway.retry(id);
        }
        self.connect(id);
    }
}
