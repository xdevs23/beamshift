// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::extract::State;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::response::{IntoResponse, Response};
use beamshift_contracts::{
    ChangeTopic as WireTopic, ClientMessage, PROTOCOL_VERSION, ServerMessage,
};
use beamshift_core::access::{
    AccessLinkId, AccessibleProjects, EffectiveRolePermissions, Permission, RoleId,
};
use beamshift_core::change::{ChangeScope, ChangeSignal, ChangeTopic};
use beamshift_core::store::Database;
use beamshift_ledger::bus::AttachOutcome;
use beamshift_server::build_info;
use beamshift_store::SqliteStore;
use futures_util::{SinkExt, StreamExt};
use tracing::{debug, warn};

use crate::auth::AuthenticatedSession;
use crate::routes::ServerContext;
use crate::session_sockets::{
    SessionSocketGuard, SocketPermissionCheck, register_and_verify_socket, wait_until_unix_millis,
};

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
    let subject = SocketSubject {
        role_id: session.session.role_id,
        link_id: session.session.link_id,
    };
    let expires_at = session.session.effective_expires_at();
    upgrade
        .on_upgrade(move |socket| serve_socket(socket, subject, expires_at, socket_guard, context))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SocketSubject {
    pub role_id: RoleId,
    pub link_id: AccessLinkId,
}

async fn serve_socket(
    socket: WebSocket,
    subject: SocketSubject,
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

    let (mut changes, _fresh_attach_replays_nothing) = context.bus.attach(None);
    let mut last_seen_seq = None;
    let expiry = wait_until_unix_millis(expires_at);
    tokio::pin!(expiry);

    let handoff_notice = context.handoff_notice.clone();
    loop {
        tokio::select! {
            () = handoff_notice.cancelled() => {
                send_restart_close(&mut sink).await;
                break;
            }
            () = stop.cancelled() => {
                send_plain_close(&mut sink, "cancellation").await;
                break;
            }
            () = &mut expiry => {
                send_plain_close(&mut sink, "session expiry").await;
                break;
            }
            incoming = stream.next() => {
                let Some(frame_result) = incoming else {
                    break;
                };
                match frame_result {
                    Ok(Message::Text(text)) => {
                        if handle_client_text(&mut sink, text.as_str()).await.is_err() {
                            break;
                        }
                    }
                    Ok(Message::Close(_)) => break,
                    Ok(Message::Ping(payload)) => {
                        if sink.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Ok(Message::Pong(_) | Message::Binary(_)) => {}
                    Err(error) => {
                        debug!(%error, "WebSocket read ended");
                        break;
                    }
                }
            }
            pushed = changes.recv() => {
                let topic = if let Some(envelope) = pushed {
                    last_seen_seq = Some(envelope.seq);
                    match load_live_permissions(&context.store, subject.role_id).await {
                        LivePermissionLookup::Allowed(perms) => {
                            if !signal_allowed_for_permissions(&envelope.event, &perms, subject) {
                                continue;
                            }
                        }
                        LivePermissionLookup::RoleMissing => {
                            if let Err(err) = sink.send(Message::Close(None)).await {
                                debug!(%err, "failed to close WebSocket after role removal");
                            }
                            break;
                        }
                        LivePermissionLookup::Error => continue,
                    }
                    map_topic(envelope.event.topic)
                } else {
                    let (reattached, outcome) = context.bus.attach(last_seen_seq);
                    changes = reattached;
                    if let AttachOutcome::Replayed { .. } = outcome {
                        continue;
                    }
                    WireTopic::System
                };
                let outbound = ServerMessage::Changed { topic };
                if send_message(&mut sink, &outbound).await.is_err() {
                    break;
                }
            }
        }
    }
    drop(socket_guard);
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
            | ChangeTopic::TitleSettings
            | ChangeTopic::Voice => true,
            ChangeTopic::Projects => {
                perms.allows_untargeted(Permission::ProjectsRead)
                    || perms.allows_any_project(Permission::ProjectRead)
            }
            ChangeTopic::Tabs => {
                perms.accessible_project_ids(Permission::ProjectVmRead) == AccessibleProjects::All
                    || perms.accessible_project_ids(Permission::ProjectShellLocal)
                        == AccessibleProjects::All
                    || perms.allows_untargeted(Permission::HostScratchUse)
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
            | ChangeTopic::Catalog
            | ChangeTopic::TitleSettings
            | ChangeTopic::Voice
            | ChangeTopic::Access => false,
        },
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
    }
}

async fn handle_client_text(
    sink: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    text: &str,
) -> Result<(), ()> {
    let Ok(message) = serde_json::from_str::<ClientMessage>(text) else {
        debug!("ignoring unrecognized client WebSocket message");
        return Ok(());
    };
    match message {
        ClientMessage::Ping { seq } => send_message(sink, &ServerMessage::Pong { seq }).await,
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
    })
}

async fn send_restart_close(sink: &mut futures_util::stream::SplitSink<WebSocket, Message>) {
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

async fn send_plain_close(
    sink: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    reason: &'static str,
) {
    if let Err(err) = sink.send(Message::Close(None)).await {
        debug!(%err, reason, "failed to send WebSocket close frame");
    }
}

async fn send_message(
    sink: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    message: &ServerMessage,
) -> Result<(), ()> {
    let Ok(encoded) = serde_json::to_string(message) else {
        return Err(());
    };
    sink.send(Message::Text(encoded.into()))
        .await
        .map_err(|_| ())
}

const fn map_topic(topic: ChangeTopic) -> WireTopic {
    match topic {
        ChangeTopic::System => WireTopic::System,
        ChangeTopic::Projects => WireTopic::Projects,
        ChangeTopic::Tabs => WireTopic::Tabs,
        ChangeTopic::Board => WireTopic::Board,
        ChangeTopic::Ledger => WireTopic::Ledger,
        ChangeTopic::Catalog => WireTopic::Catalog,
        ChangeTopic::TitleSettings => WireTopic::TitleSettings,
        ChangeTopic::Hostdo => WireTopic::Hostdo,
        ChangeTopic::Voice => WireTopic::Voice,
        ChangeTopic::Schedules => WireTopic::Schedules,
        ChangeTopic::Access => WireTopic::Access,
        ChangeTopic::HostTls => WireTopic::HostTls,
        ChangeTopic::ManagerDrafts => WireTopic::ManagerDrafts,
        ChangeTopic::CodingDrafts => WireTopic::CodingDrafts,
        ChangeTopic::BoardDrafts => WireTopic::BoardDrafts,
    }
}
