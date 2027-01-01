// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::VecDeque;
use std::sync::Mutex;

use beamshift_actor::lock_unpoison;
use beamshift_core::change::{ChangeBus, ChangeSignal, ChangeTopic};
use beamshift_core::host_command::HostCommandId;
use beamshift_core::terminal::{ClipboardLifecycle, TabExitHook, TabId, TabMeta, TabOwner};
use beamshift_daemon_protocol::protocol::{HostCommandRequestWire, ServerEvent};
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

const EVENT_BACKLOG: usize = 512;
const REPLACED_SERVER_IDS_KEPT: usize = 128;

struct AttachedServer {
    attach_seq: u64,
    server_id: String,
    events: mpsc::Sender<ServerEvent>,
    replaced: CancellationToken,
    overflowed: CancellationToken,
}

pub struct ServerSubscription {
    pub attach_seq: u64,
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
    last_attach_seq: u64,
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
        let mut state = lock_unpoison(&self.state);
        if state.replaced_server_ids.contains(&server_id) {
            return ServerAttach::AlreadyReplaced;
        }
        if let Some(previous) = state.attached.take() {
            previous.replaced.cancel();
            if previous.server_id != server_id {
                state.remember_replaced(previous.server_id);
            }
        }
        state.last_attach_seq += 1;
        let attach_seq = state.last_attach_seq;
        let (sender, receiver) = mpsc::channel(EVENT_BACKLOG);
        let replaced = CancellationToken::new();
        let overflowed = CancellationToken::new();
        state.attached = Some(AttachedServer {
            attach_seq,
            server_id,
            events: sender,
            replaced: replaced.clone(),
            overflowed: overflowed.clone(),
        });
        ServerAttach::Subscribed(ServerSubscription {
            attach_seq,
            events: receiver,
            replaced,
            overflowed,
        })
    }

    pub fn detach_server(&self, attach_seq: u64) -> bool {
        let mut state = lock_unpoison(&self.state);
        if state
            .attached
            .as_ref()
            .is_some_and(|server| server.attach_seq == attach_seq)
        {
            state.attached = None;
        }
        state.attached.is_none()
    }

    pub fn is_server_attached(&self, attach_seq: u64) -> bool {
        lock_unpoison(&self.state)
            .attached
            .as_ref()
            .is_some_and(|server| server.attach_seq == attach_seq)
    }

    pub fn has_attached_server(&self) -> bool {
        lock_unpoison(&self.state).attached.is_some()
    }

    pub fn relay_host_command_pending(&self, request: HostCommandRequestWire) -> bool {
        self.relay(ServerEvent::HostCommandPending(Box::new(request)))
    }

    pub fn relay_host_command_cancelled(&self, id: &HostCommandId) {
        self.relay_if_attached(ServerEvent::HostCommandCancelled {
            id: id.as_str().to_owned(),
        });
    }

    fn relay_if_attached(&self, event: ServerEvent) {
        if !self.relay(event) {
            debug!("no attached server took a daemon event");
        }
    }

    fn relay(&self, event: ServerEvent) -> bool {
        let mut state = lock_unpoison(&self.state);
        let delivery = match state.attached.as_ref() {
            Some(server) => server.events.try_send(event),
            None => return false,
        };
        match delivery {
            Ok(()) => true,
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
                false
            }
            Err(TrySendError::Closed(_)) => {
                state.attached = None;
                false
            }
        }
    }
}

impl ChangeBus for ServerEventRelay {
    fn publish(&self, signal: ChangeSignal) {
        match signal.topic {
            ChangeTopic::Tabs => self.relay_if_attached(ServerEvent::TabsChanged),
            ChangeTopic::System
            | ChangeTopic::Projects
            | ChangeTopic::Board
            | ChangeTopic::Ledger
            | ChangeTopic::Catalog
            | ChangeTopic::Hostdo
            | ChangeTopic::Voice
            | ChangeTopic::Schedules
            | ChangeTopic::Access
            | ChangeTopic::HostTls
            | ChangeTopic::DaemonRollout
            | ChangeTopic::ManagerDrafts
            | ChangeTopic::CodingDrafts
            | ChangeTopic::BoardDrafts
            | ChangeTopic::GitPrompts => {}
        }
    }
}

impl ClipboardLifecycle for ServerEventRelay {
    fn bind_vm(&self, tab_id: &TabId, vm_id: &str) {
        self.relay_if_attached(ServerEvent::TabVmBound {
            tab_id: tab_id.as_str().to_owned(),
            vm_id: vm_id.to_owned(),
        });
    }

    fn release_tab(&self, tab_id: &TabId, owner: &TabOwner) {
        self.relay_if_attached(ServerEvent::TabReleased {
            tab_id: tab_id.as_str().to_owned(),
            owner: Some(owner.clone().into()),
        });
    }
}

impl TabExitHook for ServerEventRelay {
    fn tab_exited(&self, meta: &TabMeta) {
        self.relay_if_attached(ServerEvent::TabExited {
            meta: Box::new(meta.clone().into()),
        });
    }

    fn tab_closed(&self, tab_id: &TabId, owner: &TabOwner) {
        self.relay_if_attached(ServerEvent::TabClosed {
            tab_id: tab_id.as_str().to_owned(),
            owner: owner.clone().into(),
        });
    }
}
