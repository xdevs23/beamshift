// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use beamshift_contracts::ResolvedPathEntry;
use beamshift_guest_wire::{VmFilePollCommand, VmFileStatEntry};
use tokio::sync::oneshot;
use tokio::time::timeout;
use tracing::debug;
use uuid::Uuid;

use super::{
    STREAM_HANDSHAKE_TIMEOUT, VmFileBroker, VmFileFailure, authorized_vm_token, lock_unpoison,
    take_authorized_entry,
};
use crate::routes::ServerContext;

pub struct PendingVmStat {
    expected_token: String,
    reply_tx: oneshot::Sender<Vec<ResolvedPathEntry>>,
}

struct PendingStatGuard<'broker> {
    stats: &'broker Mutex<HashMap<String, PendingVmStat>>,
    request_id: String,
}

impl Drop for PendingStatGuard<'_> {
    fn drop(&mut self) {
        if lock_unpoison(self.stats).remove(&self.request_id).is_some() {
            debug!(request_id = %self.request_id, "VM stat request ended before the guest replied");
        }
    }
}

impl VmFileBroker {
    pub async fn stat_in_vm(
        &self,
        vm_token: &str,
        cwd: Option<&str>,
        paths: Vec<String>,
    ) -> Result<Vec<ResolvedPathEntry>, VmFileFailure> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let Some(tx) = self.sender_for_vm(vm_token) else {
            return Err(VmFileFailure::Unavailable);
        };

        let request_id = Uuid::new_v4().simple().to_string();
        let (reply_tx, reply_rx) = oneshot::channel();
        let entry = PendingVmStat {
            expected_token: vm_token.to_owned(),
            reply_tx,
        };
        if lock_unpoison(&self.stats)
            .insert(request_id.clone(), entry)
            .is_some()
        {
            return Err(VmFileFailure::Internal);
        }
        let guard = PendingStatGuard {
            stats: &self.stats,
            request_id: request_id.clone(),
        };

        let command = VmFilePollCommand::Stat {
            request_id,
            cwd: cwd.map(str::to_owned),
            paths,
        };
        if tx.try_send(command).is_err() {
            drop(guard);
            return Err(VmFileFailure::Internal);
        }

        let outcome = timeout(STREAM_HANDSHAKE_TIMEOUT, reply_rx).await;
        drop(guard);

        match outcome {
            Ok(Ok(entries)) => Ok(entries),
            Ok(Err(_)) => Err(VmFileFailure::Internal),
            Err(_) => Err(VmFileFailure::Timeout),
        }
    }

    fn take_stat(
        &self,
        request_id: &str,
        presented_token: &str,
    ) -> Result<PendingVmStat, StatusCode> {
        take_authorized_entry(&self.stats, request_id, presented_token, |entry| {
            &entry.expected_token
        })
    }
}

pub async fn receive_stat_results(
    State(context): State<Arc<ServerContext>>,
    AxumPath(request_id): AxumPath<String>,
    headers: HeaderMap,
    Json(entries): Json<Vec<VmFileStatEntry>>,
) -> Response {
    let Some(token) = authorized_vm_token(&headers, &context.clipboard) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let entry = match context.vm_files.take_stat(&request_id, token) {
        Ok(entry) => entry,
        Err(status) => return status.into_response(),
    };
    let resolved_entries = entries
        .into_iter()
        .map(|item| ResolvedPathEntry {
            raw: item.raw,
            resolved: item.resolved,
        })
        .collect();
    if entry.reply_tx.send(resolved_entries).is_err() {
        debug!(%request_id, "stat caller stopped waiting before the guest replied");
    }
    StatusCode::NO_CONTENT.into_response()
}
