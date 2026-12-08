// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};

use beamshift_core::change::{ChangeBus, ChangeSignal, ChangeTopic};
use beamshift_core::terminal::{TabId, TabMeta};
use beamshift_daemon::protocol::ServerEvent;
use beamshift_pty::{ClipboardLifecycle, TabExitHook};
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

const EVENT_BACKLOG: usize = 512;
const REPLACED_SERVER_IDS_KEPT: usize = 128;

struct AttachedServer {
    server_id: String,
    events: mpsc::Sender<ServerEvent>,
    replaced: CancellationToken,
    overflowed: CancellationToken,
}

pub struct ServerSubscription {
    pub events: mpsc::Receiver<ServerEvent>,
    pub replaced: CancellationToken,
    pub overflowed: CancellationToken,
}

pub enum ServerAttach {
    Subscribed(ServerSubscription),
    AlreadyReplaced,
}

#[derive(Default)]
struct RelayState {
    attached: Option<AttachedServer>,
    replaced_server_ids: VecDeque<String>,
}

impl RelayState {
    fn remember_replaced(&mut self, server_id: String) {
        if self.replaced_server_ids.len() == REPLACED_SERVER_IDS_KEPT {
            drop(self.replaced_server_ids.pop_front());
        }
        self.replaced_server_ids.push_back(server_id);
    }
}

#[derive(Default)]
pub struct ServerEventRelay {
    state: Mutex<RelayState>,
}

impl ServerEventRelay {
    pub fn attach_server(&self, server_id: String) -> ServerAttach {
        let mut state = self.lock_state();
        if state.replaced_server_ids.contains(&server_id) {
            return ServerAttach::AlreadyReplaced;
        }
        if let Some(previous) = state.attached.take() {
            previous.replaced.cancel();
            if previous.server_id != server_id {
                state.remember_replaced(previous.server_id);
            }
        }
        let (sender, receiver) = mpsc::channel(EVENT_BACKLOG);
        let replaced = CancellationToken::new();
        let overflowed = CancellationToken::new();
        state.attached = Some(AttachedServer {
            server_id,
            events: sender,
            replaced: replaced.clone(),
            overflowed: overflowed.clone(),
        });
        ServerAttach::Subscribed(ServerSubscription {
            events: receiver,
            replaced,
            overflowed,
        })
    }

    fn relay(&self, event: ServerEvent) {
        let mut state = self.lock_state();
        let delivery = match state.attached.as_ref() {
            Some(server) => server.events.try_send(event),
            None => return,
        };
        match delivery {
            Ok(()) => {}
            Err(TrySendError::Full(dropped)) => {
                if let Some(server) = state.attached.take() {
                    warn!(
                        server_id = %server.server_id,
                        backlog = EVENT_BACKLOG,
                        ?dropped,
                        "attached server stopped reading events, detaching it"
                    );
                    server.overflowed.cancel();
                }
            }
            Err(TrySendError::Closed(_)) => state.attached = None,
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, RelayState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl ChangeBus for ServerEventRelay {
    fn publish(&self, signal: ChangeSignal) {
        match signal.topic {
            ChangeTopic::Tabs => self.relay(ServerEvent::TabsChanged),
            ChangeTopic::System
            | ChangeTopic::Projects
            | ChangeTopic::Board
            | ChangeTopic::Ledger
            | ChangeTopic::Hostdo
            | ChangeTopic::Voice => {}
        }
    }
}

impl ClipboardLifecycle for ServerEventRelay {
    fn provision_tab(&self, tab_id: &TabId) -> Option<PathBuf> {
        debug!(tab = %tab_id, "clipboard credentials are provisioned by the attached server");
        None
    }

    fn bind_vm(&self, tab_id: &TabId, vm_id: &str) {
        self.relay(ServerEvent::TabVmBound {
            tab_id: tab_id.as_str().to_owned(),
            vm_id: vm_id.to_owned(),
        });
    }

    fn release_tab(&self, tab_id: &TabId) {
        self.relay(ServerEvent::TabReleased {
            tab_id: tab_id.as_str().to_owned(),
        });
    }
}

impl TabExitHook for ServerEventRelay {
    fn tab_exited(&self, meta: &TabMeta) {
        self.relay(ServerEvent::TabExited {
            meta: meta.clone().into(),
        });
    }
}
