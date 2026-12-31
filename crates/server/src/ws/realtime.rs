// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::FromRef;
use axum::http::StatusCode;
use beamshift_contracts::{
    ChatSubscriptionScope, GetServerDraftResponse, ManagerBlocksTailResponse, ManagerTailDeltaDto,
    PutServerDraftRequest, ServerMessage, WsSaveDraftOutcome,
};
use beamshift_core::access::{AccessStore, AuthSessionId, EffectiveRolePermissions};
use beamshift_core::change::{ChangeScope, ChangeSignal, ChangeTopic};
use beamshift_core::ledger::{BlockId, ConversationId};
use beamshift_core::project::ProjectId;
use beamshift_core::server_draft::{DraftKey, MAX_DRAFT_REQUEST_BODY_BYTES};
use tokio::task;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use super::{
    LivePermissionLookup, SocketEnd, SocketSink, SocketSubject, load_live_permissions, send_message,
};
use crate::api::ApiError;
use crate::drafts_api::{
    DeleteDraftOutcome, DraftActor, DraftLocator, SaveDraftOutcome, authorize_draft_read,
    can_read_draft, delete_draft_entry, load_draft, save_draft,
};
use crate::manager_api::{
    ConversationReadScope, ConversationTailRequest, PaginationApiState,
    load_conversation_tail_for_kind,
};
use crate::routes::ServerContext;

pub(super) const MAX_CONVERSATION_SUBS: usize = 16;
pub(super) const MAX_DRAFT_SUBS: usize = 16;

struct ConversationSubscription {
    scope: ConversationReadScope,
    conversation_id: ConversationId,
    after_block_id: Option<BlockId>,
    changed: bool,
    last_sent: Option<ManagerBlocksTailResponse>,
}

impl ConversationSubscription {
    fn tail_request(&self) -> ConversationTailRequest {
        ConversationTailRequest {
            project_id: self.scope.project_id().cloned(),
            kind: self.scope.kind(),
            conv_id: self.conversation_id,
            after_block_id: self.after_block_id,
        }
    }

    fn accept_tail(
        &mut self,
        mut tail: ManagerBlocksTailResponse,
    ) -> Option<ManagerBlocksTailResponse> {
        self.changed = false;
        let delta = std::mem::take(&mut tail.delta);
        let newest = delta.newest_loaded_block_id.map(BlockId::new);
        let has_delta = delta.reset_required
            || !delta.blocks.is_empty()
            || !delta.updated_blocks.is_empty()
            || !delta.removed_block_ids.is_empty()
            || newest.is_some_and(|newest| Some(newest) != self.after_block_id);
        if !has_delta && self.last_sent.as_ref() == Some(&tail) {
            return None;
        }
        if !delta.reset_required && newest.is_some() {
            self.after_block_id = newest;
        }
        self.last_sent = Some(tail.clone());
        Some(ManagerBlocksTailResponse { delta, ..tail })
    }
}

struct DraftSubscription {
    key: DraftKey,
    changed: bool,
    last_sent: Option<GetServerDraftResponse>,
}

pub(super) struct RealtimeSession {
    context: Arc<ServerContext>,
    subject: SocketSubject,
    session_id: AuthSessionId,
    stop: CancellationToken,
    conversations: BTreeMap<u64, ConversationSubscription>,
    drafts: BTreeMap<u64, DraftSubscription>,
}

impl RealtimeSession {
    pub(super) const fn new(
        context: Arc<ServerContext>,
        subject: SocketSubject,
        session_id: AuthSessionId,
        stop: CancellationToken,
    ) -> Self {
        Self {
            context,
            subject,
            session_id,
            stop,
            conversations: BTreeMap::new(),
            drafts: BTreeMap::new(),
        }
    }

    pub(super) const fn subject(&self) -> SocketSubject {
        self.subject
    }

    pub(super) async fn subscribe_conversation(
        &mut self,
        sink: &mut SocketSink,
        sub_id: u64,
        scope: ChatSubscriptionScope,
        conversation_id: i64,
        after_block_id: i64,
    ) -> Result<(), SocketEnd> {
        self.unsubscribe_conversation(sub_id);
        if self.conversations.len() >= MAX_CONVERSATION_SUBS {
            debug!(sub_id, "rejected conversation subscription over the limit");
            return Ok(());
        }
        let scope = conversation_read_scope(scope);
        let permissions = self.verify_access().await?;
        if permissions.is_none_or(|perms| scope.require_read(&perms).is_err()) {
            debug!(sub_id, "rejected conversation subscription");
            return Ok(());
        }
        let subscription = ConversationSubscription {
            scope,
            conversation_id: ConversationId::new(conversation_id),
            after_block_id: (after_block_id > 0).then(|| BlockId::new(after_block_id)),
            changed: true,
            last_sent: None,
        };
        drop(self.conversations.insert(sub_id, subscription));
        self.push_conversation(sink, sub_id).await
    }

    pub(super) fn unsubscribe_conversation(&mut self, sub_id: u64) {
        drop(self.conversations.remove(&sub_id));
    }

    pub(super) async fn subscribe_draft(
        &mut self,
        sink: &mut SocketSink,
        sub_id: u64,
        locator: DraftLocator,
    ) -> Result<(), SocketEnd> {
        self.unsubscribe_draft(sub_id);
        if self.drafts.len() >= MAX_DRAFT_SUBS {
            debug!(sub_id, "rejected draft subscription over the limit");
            return Ok(());
        }
        let Some(permissions) = self.verify_access().await? else {
            return Ok(());
        };
        let key = match authorize_draft_read(&permissions, locator) {
            Ok(key) => key,
            Err(err) => {
                debug!(
                    sub_id,
                    code = err.error_code(),
                    "rejected draft subscription"
                );
                return Ok(());
            }
        };
        let subscription = DraftSubscription {
            key,
            changed: true,
            last_sent: None,
        };
        drop(self.drafts.insert(sub_id, subscription));
        self.push_draft(sink, sub_id).await
    }

    pub(super) fn unsubscribe_draft(&mut self, sub_id: u64) {
        drop(self.drafts.remove(&sub_id));
    }

    pub(super) async fn save_draft(
        &self,
        sink: &mut SocketSink,
        req_id: u64,
        project_id: Option<String>,
        request: PutServerDraftRequest,
        frame_bytes: usize,
    ) -> Result<(), SocketEnd> {
        let outcome = if frame_bytes > MAX_DRAFT_REQUEST_BODY_BYTES {
            WsSaveDraftOutcome::Error {
                status: StatusCode::PAYLOAD_TOO_LARGE.as_u16(),
                code: Some(String::from("draft_request_too_large")),
                message: String::from("Draft request exceeds maximum allowed size."),
            }
        } else {
            match self.verify_access().await? {
                None => save_error(&access_check_failed()),
                Some(permissions) => {
                    let actor = DraftActor {
                        permissions: &permissions,
                        link_id: self.subject.link_id,
                    };
                    let project_id = project_id.map(ProjectId::new);
                    match save_draft(&self.context, actor, project_id, request).await {
                        Ok(SaveDraftOutcome::Saved(saved)) => WsSaveDraftOutcome::Saved(saved),
                        Ok(SaveDraftOutcome::Conflict(conflict)) => {
                            WsSaveDraftOutcome::Conflict(conflict)
                        }
                        Err(err) => save_error(&err),
                    }
                }
            }
        };
        send_message(sink, &ServerMessage::DraftSaved { req_id, outcome }).await
    }

    pub(super) async fn delete_draft(
        &self,
        sink: &mut SocketSink,
        req_id: u64,
        locator: DraftLocator,
        expected_revision: Option<i64>,
    ) -> Result<(), SocketEnd> {
        let outcome = match self.verify_access().await? {
            None => Err(access_check_failed()),
            Some(permissions) => {
                let actor = DraftActor {
                    permissions: &permissions,
                    link_id: self.subject.link_id,
                };
                delete_draft_entry(&self.context, actor, locator, expected_revision).await
            }
        };
        let reply = match outcome {
            Ok(DeleteDraftOutcome::Cleared | DeleteDraftOutcome::AlreadyEmpty) => {
                ServerMessage::DraftDeleted {
                    req_id,
                    ok: true,
                    status: None,
                    code: None,
                    message: None,
                }
            }
            Ok(DeleteDraftOutcome::Conflict(conflict)) => ServerMessage::DraftDeleted {
                req_id,
                ok: false,
                status: Some(StatusCode::CONFLICT.as_u16()),
                code: Some(conflict.code),
                message: Some(conflict.message),
            },
            Err(err) => ServerMessage::DraftDeleted {
                req_id,
                ok: false,
                status: Some(err.status_code().as_u16()),
                code: Some(err.error_code().to_owned()),
                message: Some(err.message().to_owned()),
            },
        };
        send_message(sink, &reply).await
    }

    pub(super) fn mark_changed(&mut self, signal: &ChangeSignal) {
        if signal.topic == ChangeTopic::Ledger {
            for subscription in self.conversations.values_mut() {
                subscription.changed |=
                    scope_covers(&signal.scope, subscription.scope.project_id());
            }
        }
        for subscription in self.drafts.values_mut() {
            subscription.changed |= signal.topic == subscription.key.scope_kind.change_topic()
                && scope_covers(&signal.scope, subscription.key.project_id.as_ref());
        }
    }

    pub(super) fn mark_all_changed(&mut self) {
        for subscription in self.conversations.values_mut() {
            subscription.changed = true;
        }
        for subscription in self.drafts.values_mut() {
            subscription.changed = true;
        }
    }

    pub(super) fn drop_unreadable(&mut self, permissions: &EffectiveRolePermissions) {
        self.conversations
            .retain(|_, subscription| subscription.scope.require_read(permissions).is_ok());
        self.drafts
            .retain(|_, subscription| can_read_draft(permissions, &subscription.key));
    }

    pub(super) async fn push_changed(&mut self, sink: &mut SocketSink) -> Result<(), SocketEnd> {
        let conversations: Vec<u64> = self
            .conversations
            .iter()
            .filter_map(|(sub_id, subscription)| subscription.changed.then_some(*sub_id))
            .collect();
        for sub_id in conversations {
            self.push_conversation(sink, sub_id).await?;
        }
        let drafts: Vec<u64> = self
            .drafts
            .iter()
            .filter_map(|(sub_id, subscription)| subscription.changed.then_some(*sub_id))
            .collect();
        for sub_id in drafts {
            self.push_draft(sink, sub_id).await?;
        }
        Ok(())
    }

    async fn push_conversation(
        &mut self,
        sink: &mut SocketSink,
        sub_id: u64,
    ) -> Result<(), SocketEnd> {
        let Some(request) = self
            .conversations
            .get(&sub_id)
            .map(ConversationSubscription::tail_request)
        else {
            return Ok(());
        };
        let loaded =
            load_conversation_tail_for_kind(&PaginationApiState::from_ref(&self.context), request)
                .await;
        let Some(permissions) = self.verify_access().await? else {
            return Ok(());
        };
        let Some(subscription) = self.conversations.get_mut(&sub_id) else {
            return Ok(());
        };
        if subscription.scope.require_read(&permissions).is_err() {
            self.unsubscribe_conversation(sub_id);
            return Ok(());
        }
        let pushed = match loaded {
            Ok(tail) => subscription.accept_tail(tail),
            Err(err) => {
                debug!(
                    ?err,
                    sub_id, "ending conversation subscription after a failed read"
                );
                let reload = subscription.last_sent.take().map(request_full_reload);
                self.unsubscribe_conversation(sub_id);
                reload
            }
        };
        let Some(tail) = pushed else {
            return Ok(());
        };
        let tail = Box::new(tail);
        send_message(sink, &ServerMessage::ConversationTail { sub_id, tail }).await
    }

    async fn push_draft(&mut self, sink: &mut SocketSink, sub_id: u64) -> Result<(), SocketEnd> {
        let Some(key) = self.drafts.get(&sub_id).map(|sub| sub.key.clone()) else {
            return Ok(());
        };
        let loaded = load_draft(&self.context, key).await;
        let Some(permissions) = self.verify_access().await? else {
            return Ok(());
        };
        let Some(subscription) = self.drafts.get_mut(&sub_id) else {
            return Ok(());
        };
        if !can_read_draft(&permissions, &subscription.key) {
            self.unsubscribe_draft(sub_id);
            return Ok(());
        }
        let response = match loaded {
            Ok(response) => response,
            Err(err) => {
                debug!(
                    sub_id,
                    code = err.error_code(),
                    "failed to read subscribed draft"
                );
                if err.status_code().is_client_error() {
                    self.unsubscribe_draft(sub_id);
                }
                return Ok(());
            }
        };
        subscription.changed = false;
        if subscription.last_sent.as_ref() == Some(&response) {
            return Ok(());
        }
        subscription.last_sent = Some(response.clone());
        send_message(sink, &ServerMessage::DraftSnapshot { sub_id, response }).await
    }

    async fn verify_access(&self) -> Result<Option<Arc<EffectiveRolePermissions>>, SocketEnd> {
        if self.stop.is_cancelled() {
            return Err(SocketEnd::Revoked);
        }
        let store = Arc::clone(&self.context.store);
        let session_id = self.session_id;
        match task::spawn_blocking(move || store.is_auth_session_active(session_id)).await {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => return Err(SocketEnd::Revoked),
            Ok(Err(err)) => {
                warn!(%err, "failed to verify auth session for WebSocket");
                return Ok(None);
            }
            Err(err) => {
                warn!(%err, "auth session check task failed for WebSocket");
                return Ok(None);
            }
        }
        match load_live_permissions(&self.context.store, self.subject.role_id).await {
            LivePermissionLookup::Allowed(permissions) => Ok(Some(permissions)),
            LivePermissionLookup::RoleMissing => Err(SocketEnd::Revoked),
            LivePermissionLookup::Error => Ok(None),
        }
    }
}

fn conversation_read_scope(scope: ChatSubscriptionScope) -> ConversationReadScope {
    match scope {
        ChatSubscriptionScope::Manager { project_id } => {
            ConversationReadScope::Manager(ProjectId::new(project_id))
        }
        ChatSubscriptionScope::Coding { project_id } => {
            ConversationReadScope::Coding(ProjectId::new(project_id))
        }
        ChatSubscriptionScope::Scratch => ConversationReadScope::Scratch,
    }
}

fn scope_covers(changed: &ChangeScope, project_id: Option<&ProjectId>) -> bool {
    match changed {
        ChangeScope::Global => true,
        ChangeScope::Project(changed_project) => project_id == Some(changed_project),
        ChangeScope::Scratch => project_id.is_none(),
        ChangeScope::Projects
        | ChangeScope::HomeTerminal
        | ChangeScope::HostHarnesses
        | ChangeScope::HostCommands
        | ChangeScope::HostDashboard
        | ChangeScope::HostNetwork
        | ChangeScope::Catalog
        | ChangeScope::Voice
        | ChangeScope::Access
        | ChangeScope::AccessRole(_)
        | ChangeScope::AccessLink(_)
        | ChangeScope::AuthSession(_) => false,
    }
}

fn request_full_reload(last_sent: ManagerBlocksTailResponse) -> ManagerBlocksTailResponse {
    ManagerBlocksTailResponse {
        delta: ManagerTailDeltaDto {
            reset_required: true,
            ..ManagerTailDeltaDto::default()
        },
        ..last_sent
    }
}

fn access_check_failed() -> ApiError {
    ApiError::internal("failed to verify access")
}

fn save_error(err: &ApiError) -> WsSaveDraftOutcome {
    WsSaveDraftOutcome::Error {
        status: err.status_code().as_u16(),
        code: Some(err.error_code().to_owned()),
        message: err.message().to_owned(),
    }
}
