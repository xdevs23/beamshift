// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::extract::State;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::response::{IntoResponse, Response};
use beamshift_contracts::{
    ChangeTopic as WireTopic, ClientMessage, PROTOCOL_VERSION, ServerMessage,
};
use beamshift_core::access::{
    AccessLinkId, AccessibleProjects, AuthSessionId, EffectiveRolePermissions, Permission, RoleId,
};
use beamshift_core::change::{ChangeScope, ChangeSignal, ChangeTopic};
use beamshift_core::project::ProjectId;
use beamshift_core::store::Database;
use beamshift_ledger::bus::{AttachOutcome, PUSH_REPLAY_CAPACITY, PushEnvelope};
use beamshift_server::build_info;
use beamshift_store::SqliteStore;
use futures_util::stream::SplitSink;
use futures_util::{SinkExt, StreamExt};
use tracing::{debug, warn};

use crate::auth::AuthenticatedSession;
use crate::drafts_api::DraftLocator;
use crate::routes::ServerContext;
use crate::session_sockets::{
    SessionSocketGuard, SocketPermissionCheck, register_and_verify_socket, wait_until_unix_millis,
};

mod realtime;

use realtime::RealtimeSession;

pub async fn upgrade(
    session: AuthenticatedSession,
    upgrade: WebSocketUpgrade,
    State(context): State<Arc<ServerContext>>,
) -> Response {
    let socket_guard = match register_and_verify_socket(
        &context,
        &session,
        SocketPermissionCheck::EventsStream,
        false,
    )
    .await
    {
        Ok(guard) => guard,
        Err(rejection) => return rejection.into_response(),
    };
    let session_id = session.session.session_id;
    let subject = SocketSubject {
        auth_session: session_id,
        role_id: session.session.role_id,
        link_id: session.session.link_id,
    };
    let expires_at = session.session.effective_expires_at();
    upgrade.on_upgrade(move |socket| {
        serve_socket(
            socket,
            subject,
            session_id,
            expires_at,
            socket_guard,
            context,
        )
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SocketSubject {
    pub auth_session: AuthSessionId,
    pub role_id: RoleId,
    pub link_id: AccessLinkId,
}

async fn serve_socket(
    socket: WebSocket,
    subject: SocketSubject,
    session_id: AuthSessionId,
    expires_at: i64,
    socket_guard: SessionSocketGuard,
    context: Arc<ServerContext>,
) {
    let stop = socket_guard.token().clone();
    let (mut sink, mut stream) = socket.split();

    let Some(hello) = build_initial_hello(&context) else {
        send_plain_close(&mut sink, "handshake error").await;
        return;
    };
    if send_message(&mut sink, &hello).await.is_err() {
        return;
    }

    let (mut changes, attached) = context.bus.attach(None);
    debug!(?attached, "WebSocket attached to the change bus");
    let mut last_seen_seq = None;
    let mut realtime =
        RealtimeSession::new(Arc::clone(&context), subject, session_id, stop.clone());
    let expiry = wait_until_unix_millis(expires_at);
    tokio::pin!(expiry);

    let handoff_notice = context.handoff_notice.clone();
    loop {
        let mut batch = Vec::new();
        let progress = tokio::select! {
            biased;
            () = handoff_notice.cancelled() => {
                send_restart_close(&mut sink).await;
                break;
            }
            () = stop.cancelled() => Err(SocketEnd::Revoked),
            () = &mut expiry => {
                send_plain_close(&mut sink, "session expiry").await;
                break;
            }
            incoming = stream.next() => {
                handle_client_frame(&mut sink, &mut realtime, incoming).await
            }
            received = changes.recv_many(&mut batch, PUSH_REPLAY_CAPACITY) => {
                if received > 0 {
                    last_seen_seq = batch.last().map(|envelope| envelope.seq);
                    relay_changes(&context, &mut sink, &mut realtime, &batch).await
                } else {
                    let (reattached, outcome) = context.bus.attach(last_seen_seq);
                    changes = reattached;
                    if let AttachOutcome::Replayed { .. } = outcome {
                        continue;
                    }
                    resync_after_gap(&mut sink, &mut realtime).await
                }
            }
        };
        match progress {
            Ok(()) => {}
            Err(SocketEnd::PeerGone) => break,
            Err(SocketEnd::Revoked) => {
                send_plain_close(&mut sink, "access revoked").await;
                break;
            }
        }
    }
    drop(socket_guard);
}

type SocketSink = SplitSink<WebSocket, Message>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SocketEnd {
    PeerGone,
    Revoked,
}

async fn handle_client_frame(
    sink: &mut SocketSink,
    realtime: &mut RealtimeSession,
    incoming: Option<Result<Message, axum::Error>>,
) -> Result<(), SocketEnd> {
    match incoming {
        Some(Ok(Message::Text(text))) => handle_client_text(sink, realtime, text.as_str()).await,
        Some(Ok(Message::Ping(payload))) => sink
            .send(Message::Pong(payload))
            .await
            .map_err(|_| SocketEnd::PeerGone),
        Some(Ok(Message::Pong(_) | Message::Binary(_))) => Ok(()),
        Some(Ok(Message::Close(_))) | None => Err(SocketEnd::PeerGone),
        Some(Err(error)) => {
            debug!(%error, "WebSocket read ended");
            Err(SocketEnd::PeerGone)
        }
    }
}

async fn relay_changes(
    context: &ServerContext,
    sink: &mut SocketSink,
    realtime: &mut RealtimeSession,
    batch: &[PushEnvelope<ChangeSignal>],
) -> Result<(), SocketEnd> {
    for envelope in batch {
        realtime.mark_changed(&envelope.event);
    }
    let subject = realtime.subject();
    let permissions = match load_live_permissions(&context.store, subject.role_id).await {
        LivePermissionLookup::Allowed(permissions) => permissions,
        LivePermissionLookup::RoleMissing => return Err(SocketEnd::Revoked),
        LivePermissionLookup::Error => return Ok(()),
    };
    for envelope in batch {
        if signal_allowed_for_permissions(&envelope.event, &permissions, subject) {
            let topic = map_topic(envelope.event.topic);
            send_message(sink, &ServerMessage::Changed { topic }).await?;
        }
    }
    realtime.drop_unreadable(&permissions);
    realtime.push_changed(sink).await
}

async fn resync_after_gap(
    sink: &mut SocketSink,
    realtime: &mut RealtimeSession,
) -> Result<(), SocketEnd> {
    realtime.mark_all_changed();
    let topic = WireTopic::System;
    send_message(sink, &ServerMessage::Changed { topic }).await?;
    realtime.push_changed(sink).await
}

enum LivePermissionLookup {
    Allowed(Arc<EffectiveRolePermissions>),
    RoleMissing,
    Error,
}

async fn load_live_permissions(store: &SqliteStore, role_id: RoleId) -> LivePermissionLookup {
    match store.effective_role_permissions_async(role_id).await {
        Ok(Some(perms)) => LivePermissionLookup::Allowed(perms),
        Ok(None) => LivePermissionLookup::RoleMissing,
        Err(err) => {
            warn!(%err, role_id = role_id.as_i64(), "failed to resolve live role permissions for WebSocket");
            LivePermissionLookup::Error
        }
    }
}

pub(crate) fn signal_allowed_for_permissions(
    signal: &ChangeSignal,
    perms: &EffectiveRolePermissions,
    subject: SocketSubject,
) -> bool {
    match &signal.scope {
        ChangeScope::Global => match signal.topic {
            ChangeTopic::System
            | ChangeTopic::Catalog
            | ChangeTopic::Voice
            | ChangeTopic::DaemonRollout => true,
            ChangeTopic::Projects => {
                perms.allows_untargeted(Permission::ProjectsRead)
                    || perms.allows_any_project(Permission::ProjectRead)
            }
            ChangeTopic::Tabs => {
                perms.accessible_project_ids(Permission::ProjectVmRead) == AccessibleProjects::All
                    || perms.accessible_project_ids(Permission::ProjectShellLocal)
                        == AccessibleProjects::All
                    || perms.allows_untargeted(Permission::HostScratchUse)
                    || perms.allows_untargeted(Permission::HostShellUse)
                    || perms.allows_untargeted(Permission::HostHarnessesManage)
            }
            ChangeTopic::Board | ChangeTopic::BoardDrafts => {
                perms.accessible_project_ids(Permission::ProjectBoardRead)
                    == AccessibleProjects::All
            }
            ChangeTopic::Ledger => {
                perms.accessible_project_ids(Permission::ProjectManagerRead)
                    == AccessibleProjects::All
                    || perms.accessible_project_ids(Permission::ProjectVmRead)
                        == AccessibleProjects::All
            }
            ChangeTopic::Schedules | ChangeTopic::ManagerDrafts => {
                perms.accessible_project_ids(Permission::ProjectManagerRead)
                    == AccessibleProjects::All
            }
            ChangeTopic::Hostdo => perms.allows_untargeted(Permission::HostCommandsRead),
            ChangeTopic::HostTls => perms.allows_untargeted(Permission::HostNetworkRead),
            ChangeTopic::Access => {
                perms.allows_untargeted(Permission::AccessRolesRead)
                    || perms.allows_untargeted(Permission::AccessLinksRead)
            }
            ChangeTopic::CodingDrafts => {
                perms.accessible_project_ids(Permission::ProjectVmRead) == AccessibleProjects::All
            }
            ChangeTopic::GitPrompts => false,
        },
        ChangeScope::Projects => perms.allows_untargeted(Permission::ProjectsRead),
        ChangeScope::Project(project_id) => match signal.topic {
            ChangeTopic::Projects => {
                perms.allows_untargeted(Permission::ProjectsRead)
                    || perms.allows_project(Permission::ProjectRead, project_id)
            }
            ChangeTopic::Board | ChangeTopic::BoardDrafts => {
                perms.allows_project(Permission::ProjectBoardRead, project_id)
            }
            ChangeTopic::Ledger => {
                perms.allows_project(Permission::ProjectManagerRead, project_id)
                    || perms.allows_project(Permission::ProjectVmRead, project_id)
            }
            ChangeTopic::Schedules | ChangeTopic::ManagerDrafts => {
                perms.allows_project(Permission::ProjectManagerRead, project_id)
            }
            ChangeTopic::Tabs => {
                perms.allows_project(Permission::ProjectVmRead, project_id)
                    || perms.allows_project(Permission::ProjectShellLocal, project_id)
            }
            ChangeTopic::CodingDrafts => {
                perms.allows_project(Permission::ProjectVmRead, project_id)
            }
            ChangeTopic::System => perms.allows_project(Permission::ProjectRead, project_id),
            ChangeTopic::Hostdo
            | ChangeTopic::HostTls
            | ChangeTopic::DaemonRollout
            | ChangeTopic::Catalog
            | ChangeTopic::Voice
            | ChangeTopic::Access
            | ChangeTopic::GitPrompts => false,
        },
        ChangeScope::HomeTerminal => perms.allows_untargeted(Permission::HostShellUse),
        ChangeScope::Scratch => perms.allows_untargeted(Permission::HostScratchUse),
        ChangeScope::HostHarnesses => perms.allows_untargeted(Permission::HostHarnessesManage),
        ChangeScope::HostCommands => perms.allows_untargeted(Permission::HostCommandsRead),
        ChangeScope::HostDashboard => perms.allows_untargeted(Permission::HostDashboardRead),
        ChangeScope::HostNetwork => perms.allows_untargeted(Permission::HostNetworkRead),
        ChangeScope::Catalog | ChangeScope::Voice => true,
        ChangeScope::Access => {
            perms.allows_untargeted(Permission::AccessRolesRead)
                || perms.allows_untargeted(Permission::AccessLinksRead)
        }
        ChangeScope::AccessRole(target_role_id) => {
            subject.role_id == *target_role_id
                || perms.allows_untargeted(Permission::AccessRolesRead)
        }
        ChangeScope::AccessLink(target_link_id) => {
            subject.link_id == *target_link_id
                || perms.allows_untargeted(Permission::AccessLinksRead)
        }
        ChangeScope::AuthSession(target_session_id) => subject.auth_session == *target_session_id,
    }
}

async fn handle_client_text(
    sink: &mut SocketSink,
    realtime: &mut RealtimeSession,
    text: &str,
) -> Result<(), SocketEnd> {
    let Ok(message) = serde_json::from_str::<ClientMessage>(text) else {
        debug!("ignoring unrecognized client WebSocket message");
        return Ok(());
    };
    match message {
        ClientMessage::Ping { seq } => send_message(sink, &ServerMessage::Pong { seq }).await,
        ClientMessage::SubscribeConversation {
            sub_id,
            scope,
            conversation_id,
            after_block_id,
        } => {
            realtime
                .subscribe_conversation(sink, sub_id, scope, conversation_id, after_block_id)
                .await
        }
        ClientMessage::UnsubscribeConversation { sub_id } => {
            realtime.unsubscribe_conversation(sub_id);
            Ok(())
        }
        ClientMessage::SubscribeDraft {
            sub_id,
            project_id,
            scope_kind,
            target_id,
        } => {
            let locator = DraftLocator {
                project_id: project_id.map(ProjectId::new),
                scope_kind,
                target_id,
            };
            realtime.subscribe_draft(sink, sub_id, locator).await
        }
        ClientMessage::UnsubscribeDraft { sub_id } => {
            realtime.unsubscribe_draft(sub_id);
            Ok(())
        }
        ClientMessage::SaveDraft {
            req_id,
            project_id,
            request,
        } => {
            realtime
                .save_draft(sink, req_id, project_id, request, text.len())
                .await
        }
        ClientMessage::DeleteDraft {
            req_id,
            project_id,
            scope_kind,
            target_id,
            expected_revision,
        } => {
            let locator = DraftLocator {
                project_id: project_id.map(ProjectId::new),
                scope_kind,
                target_id,
            };
            realtime
                .delete_draft(sink, req_id, locator, expected_revision)
                .await
        }
    }
}

fn build_initial_hello(context: &ServerContext) -> Option<ServerMessage> {
    let schema_version = match context.store.status() {
        Ok(status) => status.schema_version.as_u32(),
        Err(error) => {
            warn!(%error, "failed to read store status for WebSocket handshake");
            return None;
        }
    };
    Some(ServerMessage::Hello {
        server_version: env!("CARGO_PKG_VERSION").to_owned(),
        protocol_version: PROTOCOL_VERSION,
        schema_version,
        boot_id: Some(context.boot_id.clone()),
        web_assets_hash: Some(build_info::WEB_ASSETS_HASH.to_owned()),
        components: build_info::component_versions(),
        realtime_sync: true,
    })
}

async fn send_restart_close(sink: &mut SocketSink) {
    if send_message(sink, &ServerMessage::ServerRestarting)
        .await
        .is_err()
    {
        debug!("failed to send server restarting notice on WebSocket");
    }
    let close = CloseFrame {
        code: 1012,
        reason: "server restarting".into(),
    };
    if let Err(err) = sink.send(Message::Close(Some(close))).await {
        debug!(%err, "failed to send WebSocket restart close frame");
    }
}

async fn send_plain_close(sink: &mut SocketSink, reason: &'static str) {
    if let Err(err) = sink.send(Message::Close(None)).await {
        debug!(%err, reason, "failed to send WebSocket close frame");
    }
}

async fn send_message(sink: &mut SocketSink, message: &ServerMessage) -> Result<(), SocketEnd> {
    let encoded = match serde_json::to_string(message) {
        Ok(encoded) => encoded,
        Err(error) => {
            warn!(%error, "failed to encode WebSocket message");
            return Err(SocketEnd::PeerGone);
        }
    };
    sink.send(Message::Text(encoded.into()))
        .await
        .map_err(|_| SocketEnd::PeerGone)
}

const fn map_topic(topic: ChangeTopic) -> WireTopic {
    match topic {
        ChangeTopic::System => WireTopic::System,
        ChangeTopic::Projects => WireTopic::Projects,
        ChangeTopic::Tabs => WireTopic::Tabs,
        ChangeTopic::Board => WireTopic::Board,
        ChangeTopic::Ledger => WireTopic::Ledger,
        ChangeTopic::Catalog => WireTopic::Catalog,
        ChangeTopic::Hostdo => WireTopic::Hostdo,
        ChangeTopic::Voice => WireTopic::Voice,
        ChangeTopic::Schedules => WireTopic::Schedules,
        ChangeTopic::Access => WireTopic::Access,
        ChangeTopic::HostTls => WireTopic::HostTls,
        ChangeTopic::DaemonRollout => WireTopic::DaemonRollout,
        ChangeTopic::ManagerDrafts => WireTopic::ManagerDrafts,
        ChangeTopic::CodingDrafts => WireTopic::CodingDrafts,
        ChangeTopic::BoardDrafts => WireTopic::BoardDrafts,
        ChangeTopic::GitPrompts => WireTopic::GitPrompts,
    }
}
