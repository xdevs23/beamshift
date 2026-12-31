// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use beamshift_actor::lock_unpoison;
use beamshift_core::access::{
    AccessLinkId, AccessStore, AuthSessionId, EffectiveRolePermissions, Permission, RoleId,
};
use beamshift_core::project::ProjectId;
use beamshift_core::server_draft::DraftScopeKind;
use beamshift_core::terminal::TabOwner;
use tokio::task;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::api::ApiError;
use crate::auth::{AuthenticatedSession, unauthorized_json_response};
use crate::clock::current_unix_millis;
use crate::routes::ServerContext;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SocketPermissionCheck {
    EventsStream,
    Dashboard,
    Tab {
        owner: TabOwner,
        is_local_shell: bool,
    },
    Dictate {
        project_id: Option<ProjectId>,
        scope_kind: DraftScopeKind,
    },
}

impl SocketPermissionCheck {
    #[must_use]
    pub fn is_allowed(&self, effective: &EffectiveRolePermissions) -> bool {
        match self {
            Self::EventsStream => true,
            Self::Dashboard => effective.allows_untargeted(Permission::HostDashboardRead),
            Self::Tab {
                owner: TabOwner::Project(project_id),
                is_local_shell,
            } if project_id.is_implicit_home() => {
                *is_local_shell && effective.allows_untargeted(Permission::HostShellUse)
            }
            Self::Tab {
                owner: TabOwner::Project(project_id),
                is_local_shell: true,
            } => effective.allows_project(Permission::ProjectShellLocal, project_id),
            Self::Tab {
                owner: TabOwner::Project(project_id),
                is_local_shell: false,
            } => effective.allows_project(Permission::ProjectVmUse, project_id),
            Self::Tab {
                owner: TabOwner::Scratch(_),
                ..
            } => effective.allows_untargeted(Permission::HostScratchUse),
            Self::Tab {
                owner: TabOwner::HostLogin { .. },
                ..
            } => effective.allows_untargeted(Permission::HostHarnessesManage),
            Self::Dictate {
                project_id,
                scope_kind,
            } => match (scope_kind, project_id.as_ref()) {
                (DraftScopeKind::ManagerChat, Some(pid)) => {
                    effective.allows_project(Permission::ProjectManagerWrite, pid)
                }
                (DraftScopeKind::CodingChat, Some(pid)) => {
                    effective.allows_project(Permission::ProjectVmUse, pid)
                }
                (DraftScopeKind::ScratchChat, None) => {
                    effective.allows_untargeted(Permission::HostScratchUse)
                }
                (DraftScopeKind::BoardTask | DraftScopeKind::BoardComment, Some(pid)) => {
                    effective.allows_project(Permission::ProjectBoardWrite, pid)
                }
                _ => false,
            },
        }
    }
}

#[derive(Debug, Clone)]
pub struct SocketRegistration {
    pub link_id: AccessLinkId,
    pub role_id: RoleId,
    pub session_id: AuthSessionId,
    pub required_check: SocketPermissionCheck,
}

struct RegisteredSocket {
    link_id: AccessLinkId,
    role_id: RoleId,
    session_id: AuthSessionId,
    required_check: SocketPermissionCheck,
    token: CancellationToken,
}

#[derive(Default)]
struct SocketRegistry {
    sockets: HashMap<u64, RegisteredSocket>,
    link_index: HashMap<AccessLinkId, Vec<u64>>,
    role_index: HashMap<RoleId, Vec<u64>>,
}

impl SocketRegistry {
    fn insert(&mut self, socket_id: u64, entry: RegisteredSocket) {
        let link_id = entry.link_id;
        let role_id = entry.role_id;
        let replaced = self.sockets.insert(socket_id, entry);
        debug_assert!(replaced.is_none());
        self.link_index.entry(link_id).or_default().push(socket_id);
        self.role_index.entry(role_id).or_default().push(socket_id);
    }

    fn remove_socket(&mut self, socket_id: u64) -> Option<RegisteredSocket> {
        let entry = self.sockets.remove(&socket_id)?;
        if let Some(ids) = self.link_index.get_mut(&entry.link_id) {
            ids.retain(|&id| id != socket_id);
            if ids.is_empty() {
                self.link_index.retain(|&id, _| id != entry.link_id);
            }
        }
        if let Some(ids) = self.role_index.get_mut(&entry.role_id) {
            ids.retain(|&id| id != socket_id);
            if ids.is_empty() {
                self.role_index.retain(|&id, _| id != entry.role_id);
            }
        }
        Some(entry)
    }
}

#[derive(Default)]
pub struct ActiveSessionSockets {
    next_id: AtomicU64,
    registry: Mutex<SocketRegistry>,
}

impl ActiveSessionSockets {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn register(
        self: &Arc<Self>,
        reg: SocketRegistration,
        parent: &CancellationToken,
    ) -> SessionSocketGuard {
        let socket_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let token = parent.child_token();
        let entry = RegisteredSocket {
            link_id: reg.link_id,
            role_id: reg.role_id,
            session_id: reg.session_id,
            required_check: reg.required_check,
            token: token.clone(),
        };
        lock_unpoison(&self.registry).insert(socket_id, entry);
        SessionSocketGuard {
            sockets: Arc::clone(self),
            socket_id,
            token,
        }
    }

    pub fn cancel_link(&self, link_id: AccessLinkId) -> usize {
        let tokens = {
            let mut reg = lock_unpoison(&self.registry);
            let Some(socket_ids) = reg.link_index.get(&link_id).cloned() else {
                return 0;
            };
            let mut tokens = Vec::with_capacity(socket_ids.len());
            for socket_id in socket_ids {
                if let Some(entry) = reg.remove_socket(socket_id) {
                    tracing::debug!(
                        session_id = entry.session_id.as_i64(),
                        link_id = link_id.as_i64(),
                        "cancelling active socket for revoked link"
                    );
                    tokens.push(entry.token);
                }
            }
            tokens
        };
        let count = tokens.len();
        for token in tokens {
            token.cancel();
        }
        count
    }

    pub fn recheck_role(
        &self,
        role_id: RoleId,
        effective: Option<&EffectiveRolePermissions>,
    ) -> usize {
        let tokens = {
            let mut reg = lock_unpoison(&self.registry);
            let Some(socket_ids) = reg.role_index.get(&role_id).cloned() else {
                return 0;
            };
            let mut to_cancel = Vec::new();
            for socket_id in socket_ids {
                let should_cancel = reg.sockets.get(&socket_id).is_some_and(|entry| {
                    effective.is_none_or(|perms| !entry.required_check.is_allowed(perms))
                });
                if should_cancel && let Some(entry) = reg.remove_socket(socket_id) {
                    tracing::debug!(
                        session_id = entry.session_id.as_i64(),
                        role_id = role_id.as_i64(),
                        "cancelling active socket after role permission change"
                    );
                    to_cancel.push(entry.token);
                }
            }
            to_cancel
        };
        let count = tokens.len();
        for token in tokens {
            token.cancel();
        }
        count
    }

    fn unregister(&self, socket_id: u64) {
        let removed = lock_unpoison(&self.registry).remove_socket(socket_id);
        if removed.is_none() {
            tracing::debug!(socket_id, "session socket already unregistered");
        }
    }
}

pub struct SessionSocketGuard {
    sockets: Arc<ActiveSessionSockets>,
    socket_id: u64,
    token: CancellationToken,
}

impl SessionSocketGuard {
    #[must_use]
    pub const fn token(&self) -> &CancellationToken {
        &self.token
    }
}

impl Drop for SessionSocketGuard {
    fn drop(&mut self) {
        self.sockets.unregister(self.socket_id);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocketUpgradeRejection {
    Unauthorized,
    Forbidden,
    NotFound,
}

impl IntoResponse for SocketUpgradeRejection {
    fn into_response(self) -> Response {
        match self {
            Self::Unauthorized => unauthorized_json_response(),
            Self::Forbidden => ApiError::forbidden(
                "forbidden",
                "You do not have permission to perform this action.",
            )
            .into_response(),
            Self::NotFound => StatusCode::NOT_FOUND.into_response(),
        }
    }
}

pub async fn register_and_verify_socket(
    context: &ServerContext,
    session: &AuthenticatedSession,
    required_check: SocketPermissionCheck,
    hide_permission_denial_as_not_found: bool,
) -> Result<SessionSocketGuard, SocketUpgradeRejection> {
    let reg = SocketRegistration {
        link_id: session.session.link_id,
        role_id: session.session.role_id,
        session_id: session.session.session_id,
        required_check: required_check.clone(),
    };
    let guard = context.session_sockets.register(reg, &context.shutdown);
    let store = Arc::clone(&context.store);
    let session_id = session.session.session_id;
    let role_id = session.session.role_id;
    let verification = task::spawn_blocking(move || {
        let active = store.is_auth_session_active(session_id)?;
        if !active {
            return Ok::<_, beamshift_store::StoreError>(None);
        }
        let perms = store.effective_role_permissions(role_id)?;
        Ok(perms)
    })
    .await;

    match verification {
        Ok(Ok(Some(perms))) => {
            if guard.token().is_cancelled() {
                return Err(SocketUpgradeRejection::Unauthorized);
            }
            if !required_check.is_allowed(&perms) {
                guard.token().cancel();
                return Err(if hide_permission_denial_as_not_found {
                    SocketUpgradeRejection::NotFound
                } else {
                    SocketUpgradeRejection::Forbidden
                });
            }
            Ok(guard)
        }
        Ok(Ok(None)) => {
            guard.token().cancel();
            Err(SocketUpgradeRejection::Unauthorized)
        }
        Ok(Err(err)) => {
            warn!(
                session_id = session_id.as_i64(),
                %err,
                "failed to verify auth session during WebSocket upgrade"
            );
            guard.token().cancel();
            Err(SocketUpgradeRejection::Unauthorized)
        }
        Err(err) => {
            warn!(
                session_id = session_id.as_i64(),
                %err,
                "WebSocket auth verification task failed"
            );
            guard.token().cancel();
            Err(SocketUpgradeRejection::Unauthorized)
        }
    }
}

pub async fn wait_until_unix_millis(deadline_ms: i64) {
    loop {
        let now_ms = current_unix_millis();
        let remaining_ms = deadline_ms.saturating_sub(now_ms);
        if remaining_ms <= 0 {
            return;
        }
        let step_ms = u64::try_from(remaining_ms)
            .unwrap_or(u64::MAX)
            .min(3_600_000);
        tokio::time::sleep(Duration::from_millis(step_ms)).await;
    }
}
