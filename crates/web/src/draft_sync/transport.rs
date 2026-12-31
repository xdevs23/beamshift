// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;

use beamshift_contracts::{GetServerDraftResponse, PutServerDraftRequest};

use super::model::DraftSyncTarget;
use crate::api::{self, ClientApiError, PutServerDraftOutcome};
use crate::socket::{DraftSnapshotFn, DraftSubGuard, SocketHandle};

thread_local! {
    static DRAFT_SOCKET: RefCell<Option<SocketHandle>> = const { RefCell::new(None) };
}

pub fn install_draft_socket(socket: Option<SocketHandle>) {
    DRAFT_SOCKET.with(|slot| *slot.borrow_mut() = socket);
}

fn draft_socket() -> Option<SocketHandle> {
    DRAFT_SOCKET.with(|slot| slot.borrow().clone())
}

fn realtime_draft_socket() -> Option<SocketHandle> {
    draft_socket()
        .filter(|socket| socket.supports_realtime_sync() || socket.is_realtime_sync_interrupted())
}

pub(super) fn subscribe(
    target: &DraftSyncTarget,
    on_snapshot: DraftSnapshotFn,
) -> Option<DraftSubGuard> {
    draft_socket().map(|socket| {
        socket.subscribe_draft(
            target.project_id.clone(),
            target.scope_kind,
            target.target_id.clone(),
            on_snapshot,
        )
    })
}

pub(super) async fn fetch_http(
    target: &DraftSyncTarget,
) -> Result<GetServerDraftResponse, ClientApiError> {
    api::fetch_server_draft(
        target.project_id.as_deref(),
        target.scope_kind,
        &target.target_id,
    )
    .await
}

pub(super) async fn save_live(
    project_id: Option<&str>,
    request: &PutServerDraftRequest,
) -> Result<PutServerDraftOutcome, ClientApiError> {
    match realtime_draft_socket() {
        Some(socket) => {
            socket
                .save_draft(project_id.map(str::to_owned), request.clone())
                .await
        }
        None => api::put_server_draft(project_id, request).await,
    }
}

pub(super) async fn save_http(
    project_id: Option<&str>,
    request: &PutServerDraftRequest,
) -> Result<PutServerDraftOutcome, ClientApiError> {
    api::put_server_draft(project_id, request).await
}

pub(super) async fn delete_live(
    target: &DraftSyncTarget,
    expected_revision: Option<i64>,
) -> Result<(), ClientApiError> {
    if let Some(socket) = realtime_draft_socket() {
        let deleted = socket
            .delete_draft(
                target.project_id.clone(),
                target.scope_kind,
                target.target_id.clone(),
                expected_revision,
            )
            .await;
        if deleted != Err(ClientApiError::Network) {
            return deleted;
        }
    }
    delete_http(target, expected_revision).await
}

pub(super) async fn delete_http(
    target: &DraftSyncTarget,
    expected_revision: Option<i64>,
) -> Result<(), ClientApiError> {
    api::delete_server_draft(
        target.project_id.as_deref(),
        target.scope_kind,
        &target.target_id,
        expected_revision,
    )
    .await
}
