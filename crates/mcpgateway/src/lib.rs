//! Local gateway connections and lifecycle, shared by the desktop app and CLI.

mod connections;
pub mod library;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use mcprouter::Upstreams;
use mcpstore::{ServerId, Store};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

pub use library::{ServerReport, ServerState, Session};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Stopped,
    Starting,
    Running,
    Stopping,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub phase: Phase,
    pub address: Option<SocketAddr>,
    pub tools: usize,
    pub servers: Vec<ServerReport>,
    pub error: Option<String>,
}

impl Default for Status {
    fn default() -> Self {
        Self {
            phase: Phase::Stopped,
            address: None,
            tools: 0,
            servers: Vec::new(),
            error: None,
        }
    }
}

impl Status {
    pub fn active(&self) -> bool {
        matches!(
            self.phase,
            Phase::Starting | Phase::Running | Phase::Stopping
        )
    }
}

pub struct Options {
    pub bind: SocketAddr,
    pub api_key: String,
    pub log: PathBuf,
}

/// Cancels on drop; callers can await `shutdown` before closing their UI.
pub struct Service {
    cancel: CancellationToken,
    status: watch::Receiver<Status>,
    sessions: connections::SharedSessions,
    retry: mpsc::UnboundedSender<ServerId>,
}

impl Service {
    /// Must be called on a Tokio runtime. Network work stays on that runtime.
    pub fn start(store: Arc<Store>, options: Options) -> Self {
        let cancel = CancellationToken::new();
        let (tx, status) = watch::channel(Status {
            phase: Phase::Starting,
            ..Default::default()
        });
        let stopped = cancel.clone();
        let sessions = connections::SharedSessions::default();
        let connections = connections::Connections::new(store, sessions.clone());
        let (retry, retry_rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let result = run(connections, retry_rx, options, stopped, &tx).await;
            tx.send_modify(|s| {
                s.phase = if result.is_ok() {
                    Phase::Stopped
                } else {
                    Phase::Failed
                };
                s.error = result.err();
                s.address = None;
                s.tools = 0;
            });
        });
        Self {
            cancel,
            status,
            sessions,
            retry,
        }
    }

    pub fn subscribe(&self) -> watch::Receiver<Status> {
        self.status.clone()
    }

    /// Borrow the connection without taking ownership of its shutdown.
    pub fn session(&self, id: ServerId) -> Option<Session> {
        self.sessions
            .read()
            .expect("sessions lock")
            .get(&id)
            .cloned()
    }

    pub fn reconnect(&self, id: ServerId) {
        let _ = self.retry.send(id);
    }

    pub fn stop(&self) {
        self.cancel.cancel();
    }

    pub async fn shutdown(&self) {
        self.stop();
        let mut status = self.subscribe();
        while status.borrow_and_update().active() {
            if status.changed().await.is_err() {
                break;
            }
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn run(
    mut connections: connections::Connections,
    mut retry: mpsc::UnboundedReceiver<ServerId>,
    options: Options,
    cancel: CancellationToken,
    status: &watch::Sender<Status>,
) -> Result<(), String> {
    if !options.bind.ip().is_loopback() {
        return Err("The desktop gateway must listen on this Mac only.".into());
    }
    if options.api_key.trim().is_empty() {
        return Err("Add your TypeSafe API key to start the gateway.".into());
    }
    let listener = tokio::net::TcpListener::bind(options.bind).await
        .map_err(|e| format!("Could not listen on port {}: {e}. Choose another port or stop the process using it.", options.bind.port()))?;
    let address = listener.local_addr().map_err(|e| e.to_string())?;
    let jev = mcprouter::Jev::new(options.api_key, mcprouter::jev::DEFAULT_MODEL)
        .map_err(|e| e.to_string())?;
    let log: Arc<dyn mcprouter::log::RecordSink> = Arc::new(
        mcprouter::log::JsonlLog::open(&options.log)
            .await
            .map_err(|e| format!("Could not open gateway log: {e}"))?,
    );
    // Bind the endpoint even if every upstream is temporarily unavailable.
    let gateway = build_gateway(connections.catalog(), &jev, &log).await;
    let (catalog, current) = watch::channel(gateway);
    let serving = mcprouter::serve::serve_http_updates(current, listener, cancel.clone());
    tokio::pin!(serving);
    status.send_modify(|s| {
        s.phase = Phase::Running;
        s.address = Some(address);
    });
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    let result = loop {
        let changed = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                status.send_modify(|s| s.phase = Phase::Stopping);
                break match tokio::time::timeout(Duration::from_secs(2), &mut serving).await {
                    Ok(result) => result.map_err(|e| e.to_string()),
                    Err(_) => Ok(()),
                };
            }
            result = &mut serving => break result.map_err(|e| e.to_string()),
            Some(id) = retry.recv() => connections.retry(id).await,
            _ = tick.tick() => match connections.reconcile().await {
                Ok(changed) => changed | connections.complete().await,
                Err(e) => break Err(e),
            },
        };
        if changed {
            let gateway = build_gateway(connections.catalog(), &jev, &log).await;
            status.send_modify(|s| s.tools = gateway.entries().len());
            catalog.send_replace(gateway);
        }
        let reports = connections.reports();
        status.send_if_modified(|s| {
            if s.servers == reports {
                return false;
            }
            s.servers = reports;
            true
        });
    };
    connections.shutdown().await;
    result
}

async fn build_gateway(
    live: library::Live,
    jev: &mcprouter::Jev,
    log: &Arc<dyn mcprouter::log::RecordSink>,
) -> mcprouter::Gateway {
    let router = mcprouter::Router::new(
        jev.clone(),
        Default::default(),
        live.entries(),
        None,
        Vec::new(),
    )
    .await;
    let notes = live.notes.clone();
    let gateway = mcprouter::Gateway::new(Arc::new(live), router, Some(log.clone()), notes);
    gateway.log_catalog().await;
    gateway
}
