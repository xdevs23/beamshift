// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::host_command::{HostCommandId, NewHostCommandRequest};
use beamshift_core::terminal::{TabId, TabMeta, TabOwner};
use tokio::net::UnixStream;
use tracing::debug;

use super::DaemonClientError;
use crate::frame::FrameReader;
use crate::protocol::{DaemonCapabilities, HostCommandRequestWire, ServerEvent};

pub struct ServerAttachment {
    pub daemon_pid: u32,
    pub capabilities: DaemonCapabilities,
    pub daemon_build_hash: Option<String>,
    pub live_tabs: Vec<TabMeta>,
    pub background_boots: Vec<TabMeta>,
    pub pending_host_commands: Vec<NewHostCommandRequest>,
    pub events: ServerEventStream,
}

pub struct ServerEventStream {
    reader: FrameReader<UnixStream>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonEvent {
    TabsChanged,
    TabVmBound {
        tab_id: TabId,
        vm_id: String,
    },
    TabReleased {
        tab_id: TabId,
        owner: Option<TabOwner>,
    },
    TabClosed {
        tab_id: TabId,
        owner: TabOwner,
    },
    TabExited {
        meta: Box<TabMeta>,
    },
    HostCommandPending(Box<NewHostCommandRequest>),
    HostCommandCancelled {
        id: HostCommandId,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachmentUpdate {
    Event(DaemonEvent),
    Replaced,
    Closed,
}

impl ServerAttachment {
    pub(super) async fn accept_welcome(
        mut reader: FrameReader<UnixStream>,
    ) -> Result<Self, DaemonClientError> {
        match read_event(&mut reader).await? {
            Some(ServerEvent::Welcome {
                protocol_version,
                daemon_pid,
                capabilities,
                build_hash,
                live_tabs,
                background_boots,
                pending_host_commands,
            }) => {
                let capabilities =
                    DaemonCapabilities::from_handshake(capabilities, protocol_version, daemon_pid)?;
                Ok(Self {
                    daemon_pid,
                    capabilities,
                    daemon_build_hash: build_hash,
                    live_tabs: live_tabs.into_iter().map(TabMeta::from).collect(),
                    background_boots: background_boots.into_iter().map(TabMeta::from).collect(),
                    pending_host_commands: pending_host_commands
                        .into_iter()
                        .map(parse_host_command)
                        .collect::<Result<_, _>>()?,
                    events: ServerEventStream { reader },
                })
            }
            Some(ServerEvent::ProtocolMismatch {
                daemon_protocol_version,
                daemon_pid,
            }) => Err(DaemonClientError::ProtocolMismatch {
                daemon_protocol_version,
                daemon_pid,
            }),
            Some(ServerEvent::Replaced) => Err(DaemonClientError::Replaced),
            Some(other) => Err(unexpected_event(other)),
            None => Err(DaemonClientError::ClosedWithoutReply),
        }
    }
}

impl ServerEventStream {
    pub async fn next(&mut self) -> Result<AttachmentUpdate, DaemonClientError> {
        loop {
            let Some(event) = read_event(&mut self.reader).await? else {
                return Ok(AttachmentUpdate::Closed);
            };
            let event = match event {
                ServerEvent::Replaced => return Ok(AttachmentUpdate::Replaced),
                ServerEvent::TabsChanged => DaemonEvent::TabsChanged,
                ServerEvent::TabVmBound { tab_id, vm_id } => DaemonEvent::TabVmBound {
                    tab_id: TabId::new(tab_id),
                    vm_id,
                },
                ServerEvent::TabReleased { tab_id, owner } => DaemonEvent::TabReleased {
                    tab_id: TabId::new(tab_id),
                    owner: owner.map(TabOwner::from),
                },
                ServerEvent::TabClosed { tab_id, owner } => DaemonEvent::TabClosed {
                    tab_id: TabId::new(tab_id),
                    owner: TabOwner::from(owner),
                },
                ServerEvent::TabExited { meta } => DaemonEvent::TabExited {
                    meta: Box::new((*meta).into()),
                },
                ServerEvent::HostCommandPending(request) => {
                    DaemonEvent::HostCommandPending(Box::new(parse_host_command(*request)?))
                }
                ServerEvent::HostCommandCancelled { id } => DaemonEvent::HostCommandCancelled {
                    id: HostCommandId::new(&id)
                        .map_err(|source| DaemonClientError::InvalidHostCommandId { source })?,
                },
                ServerEvent::ProtocolMismatch {
                    daemon_protocol_version,
                    daemon_pid,
                } => {
                    return Err(DaemonClientError::ProtocolMismatch {
                        daemon_protocol_version,
                        daemon_pid,
                    });
                }
                ServerEvent::Unknown => {
                    debug!("ignoring unknown event from terminal daemon");
                    continue;
                }
                welcome @ ServerEvent::Welcome { .. } => return Err(unexpected_event(welcome)),
            };
            return Ok(AttachmentUpdate::Event(event));
        }
    }
}

async fn read_event(
    reader: &mut FrameReader<UnixStream>,
) -> Result<Option<ServerEvent>, DaemonClientError> {
    reader.read().await.map_err(DaemonClientError::exchange)
}

fn parse_host_command(
    wire: HostCommandRequestWire,
) -> Result<NewHostCommandRequest, DaemonClientError> {
    NewHostCommandRequest::try_from(wire)
        .map_err(|source| DaemonClientError::InvalidHostCommandId { source })
}

fn unexpected_event(event: ServerEvent) -> DaemonClientError {
    DaemonClientError::UnexpectedEvent {
        event: Box::new(event),
    }
}
