//! Per-server connection ownership, bounded reconnects, and catalog reconciliation.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use mcpstore::{ServerId, ServerRow, Store, TransportKind};
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::Instant;

use crate::holds::Review;
use crate::library::{self, Live, Session, ToolNames};
use crate::{ServerReport, ServerState};

pub(crate) type SharedSessions = Arc<RwLock<HashMap<ServerId, Session>>>;

struct Slot {
    row: ServerRow,
    state: ServerState,
    held: usize,
    failures: u32,
    retry_at: Instant,
    generation: u64,
    pending: Option<AbortHandle>,
}

pub(crate) struct Connections {
    store: Arc<Store>,
    slots: HashMap<ServerId, Slot>,
    pub sessions: SharedSessions,
    jobs: JoinSet<(ServerId, u64, Result<Session, ServerState>)>,
    generation: u64,
    names: ToolNames,
}

impl Connections {
    pub fn new(store: Arc<Store>, sessions: SharedSessions) -> Self {
        Self {
            store,
            sessions,
            slots: HashMap::new(),
            jobs: JoinSet::new(),
            generation: 0,
            names: ToolNames::new(),
        }
    }

    /// Called without any network IO under a lock. Only changed or failed
    /// servers are replaced; healthy sessions survive edits to their neighbours.
    pub async fn reconcile(&mut self) -> Result<bool, String> {
        let rows = self.store.list_servers().map_err(|e| e.to_string())?;
        let obsolete: Vec<_> = self
            .slots
            .iter()
            .filter_map(|(&id, slot)| {
                let unchanged = rows.iter().any(|row| {
                    row.id == id
                        && row.name == slot.row.name
                        && row.config == slot.row.config
                        && row.transport_kind == slot.row.transport_kind
                        && row.gateway_enabled == slot.row.gateway_enabled
                });
                (!unchanged).then_some(id)
            })
            .collect();
        let mut changed = false;
        for id in obsolete {
            changed |= self.remove(id).await;
        }
        for row in rows {
            self.slots.entry(row.id).or_insert_with(|| Slot {
                state: if row.transport_kind == TransportKind::WebMcp {
                    ServerState::InspectionOnly
                } else if !row.gateway_enabled {
                    ServerState::Disabled
                } else {
                    ServerState::Connecting
                },
                row,
                held: 0,
                failures: 0,
                retry_at: Instant::now(),
                generation: 0,
                pending: None,
            });
        }
        let dead: Vec<_> = self
            .sessions
            .read()
            .expect("sessions lock")
            .iter()
            .filter_map(|(&id, session)| session.handle.is_closed().then_some(id))
            .collect();
        for id in dead {
            self.sessions.write().expect("sessions lock").remove(&id);
            if let Some(slot) = self.slots.get_mut(&id) {
                failed(slot, "Connection lost.".into());
            }
            changed = true;
        }
        changed |= self.refresh_accepted()?;
        self.start_due();
        Ok(changed)
    }

    /// Pick up what the user accepted in the app or the CLI since the last look.
    fn refresh_accepted(&mut self) -> Result<bool, String> {
        let revisions = self
            .store
            .gateway_review_revisions()
            .map_err(|e| e.to_string())?;
        let mut changed = false;
        for (id, session) in self.sessions.write().expect("sessions lock").iter_mut() {
            if revisions.get(id).is_some_and(|r| *r != session.revision)
                && let Some(review) = Review::load(&self.store, *id)?
            {
                session.accepted = review.accepted;
                session.revision = review.revision;
                changed = true;
            }
        }
        Ok(changed)
    }

    fn start_due(&mut self) {
        for (&id, slot) in &mut self.slots {
            if !slot.row.gateway_enabled
                || slot.row.transport_kind == TransportKind::WebMcp
                || slot.pending.is_some()
                || slot.state == ServerState::NeedsAuth
                || self
                    .sessions
                    .read()
                    .expect("sessions lock")
                    .contains_key(&id)
                || slot.retry_at > Instant::now()
            {
                continue;
            }
            self.generation += 1;
            slot.generation = self.generation;
            let generation = slot.generation;
            let row = slot.row.clone();
            let store = self.store.clone();
            slot.pending = Some(self.jobs.spawn(async move {
                (id, generation, library::connect_server(&store, &row).await)
            }));
        }
    }

    pub async fn retry(&mut self, id: ServerId) -> bool {
        // Also honours settings just saved in the UI before its next timer tick.
        let changed = self.remove(id).await;
        changed | self.reconcile().await.unwrap_or(false)
    }

    /// Drains completed attempts. A removed/edited row cannot be resurrected
    /// by a late handshake from the old configuration.
    pub async fn complete(&mut self) -> bool {
        let mut changed = false;
        while let Some(result) = self.jobs.try_join_next() {
            let Ok((id, generation, result)) = result else {
                continue;
            };
            let current = self
                .slots
                .get(&id)
                .is_some_and(|s| s.generation == generation);
            if !current {
                if let Ok(session) = result {
                    shutdown(session).await;
                }
                continue;
            }
            let slot = self.slots.get_mut(&id).expect("current slot");
            slot.pending = None;
            match result {
                Ok(session) => {
                    slot.state = ServerState::Connected {
                        tools: session.tools.len(),
                    };
                    slot.failures = 0;
                    self.sessions
                        .write()
                        .expect("sessions lock")
                        .insert(id, session);
                    changed = true;
                }
                Err(ServerState::Failed(error)) => failed(slot, error),
                Err(state) => slot.state = state,
            }
        }
        changed
    }

    async fn remove(&mut self, id: ServerId) -> bool {
        if let Some(slot) = self.slots.remove(&id)
            && let Some(job) = slot.pending
        {
            job.abort();
        }
        let session = self.sessions.write().expect("sessions lock").remove(&id);
        if let Some(session) = session {
            shutdown(session).await;
            return true;
        }
        false
    }

    pub fn reports(&self) -> Vec<ServerReport> {
        let mut reports: Vec<_> = self
            .slots
            .iter()
            .map(|(&id, slot)| {
                let mut state = slot.state.clone();
                if let ServerState::Reconnecting { retry_in_secs, .. } = &mut state {
                    *retry_in_secs = slot
                        .retry_at
                        .saturating_duration_since(Instant::now())
                        .as_secs();
                }
                ServerReport {
                    id,
                    name: slot.row.name.clone(),
                    state,
                    held: if self
                        .sessions
                        .read()
                        .expect("sessions lock")
                        .contains_key(&id)
                    {
                        slot.held
                    } else {
                        0
                    },
                }
            })
            .collect();
        reports.sort_by_key(|r| r.name.to_lowercase());
        reports
    }

    pub fn catalog(&mut self) -> Live {
        let sessions = self.sessions.read().expect("sessions lock");
        let mut rows: Vec<_> = sessions
            .iter()
            .filter_map(|(id, session)| {
                self.slots
                    .get(id)
                    .map(|slot| (slot.row.clone(), session.clone()))
            })
            .collect();
        drop(sessions);
        rows.sort_by_key(|(row, _)| row.id);
        let live = Live::catalog(&rows, &mut self.names);
        for report in &live.reports {
            if let Some(slot) = self.slots.get_mut(&report.id) {
                slot.held = report.held;
            }
        }
        live
    }

    pub async fn shutdown(&mut self) {
        self.jobs.abort_all();
        while let Some(result) = self.jobs.join_next().await {
            if let Ok((_, _, Ok(session))) = result {
                shutdown(session).await;
            }
        }
        let sessions = std::mem::take(&mut *self.sessions.write().expect("sessions lock"));
        let mut stopping = JoinSet::new();
        for session in sessions.into_values() {
            stopping.spawn(shutdown(session));
        }
        while stopping.join_next().await.is_some() {}
    }
}

fn failed(slot: &mut Slot, error: String) {
    slot.failures = slot.failures.saturating_add(1);
    let seconds = 2_u64.pow(slot.failures.saturating_sub(1).min(5)).min(30);
    slot.retry_at = Instant::now() + Duration::from_secs(seconds);
    slot.state = ServerState::Reconnecting {
        attempt: slot.failures,
        retry_in_secs: seconds,
        error,
    };
}

async fn shutdown(session: Session) {
    let _ = tokio::time::timeout(Duration::from_secs(2), session.handle.shutdown()).await;
}
