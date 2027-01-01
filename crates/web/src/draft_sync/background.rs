// SPDX-License-Identifier: AGPL-3.0-only

use wasm_bindgen_futures::spawn_local;

use super::machine_types::MAX_CONFLICT_RETRIES;
use super::model::{DraftSnapshot, DraftSyncTarget, build_put_request, merge_draft_snapshots};
use super::transport;
use crate::api::PutServerDraftOutcome;

pub(super) async fn persist_chained_handoff(
    target: &DraftSyncTarget,
    latest: DraftSnapshot,
    saved_revision: Option<i64>,
) {
    put_with_conflict_retries(target, latest, saved_revision, "handoff draft").await;
}

pub fn persist_server_draft_bg(target: DraftSyncTarget, snapshot: DraftSnapshot) {
    persist_server_draft_bg_with_rev(target, snapshot, None);
}

pub(super) fn persist_server_draft_bg_with_rev(
    target: DraftSyncTarget,
    snapshot: DraftSnapshot,
    expected_revision: Option<i64>,
) {
    if !target.is_valid() {
        return;
    }
    spawn_local(async move {
        put_with_conflict_retries(&target, snapshot, expected_revision, "background draft").await;
    });
}

pub fn merge_and_persist_server_draft_bg(
    target: DraftSyncTarget,
    incoming: DraftSnapshot,
    prepend_body: bool,
) {
    if !target.is_valid() || incoming.is_empty() {
        return;
    }
    let incoming = incoming.normalized();
    spawn_local(async move {
        if let Err(err) = merge_and_put_http(
            &target,
            &incoming,
            prepend_body,
            "background draft merge save",
        )
        .await
        {
            leptos::logging::warn!("{err}");
        }
    });
}

pub fn merge_source_into_target_server_draft_bg(
    source: DraftSyncTarget,
    target: DraftSyncTarget,
    extra: DraftSnapshot,
    clear_source: bool,
    prepend_body: bool,
) {
    if !target.is_valid() {
        return;
    }
    spawn_local(async move {
        let (source_snap, source_rev) = if source.is_valid() {
            match transport::fetch_http(&source).await {
                Ok(resp) => (
                    resp.draft
                        .as_ref()
                        .map(DraftSnapshot::from_dto)
                        .unwrap_or_default(),
                    resp.revision,
                ),
                Err(err) => {
                    leptos::logging::warn!("background source draft read failed: {err}");
                    return;
                }
            }
        } else {
            (DraftSnapshot::default(), None)
        };
        let combined_incoming = merge_draft_snapshots(&source_snap, &extra, prepend_body);
        if !combined_incoming.is_empty()
            && let Err(err) = merge_and_put_http(
                &target,
                &combined_incoming,
                prepend_body,
                "background moved draft save",
            )
            .await
        {
            leptos::logging::warn!("{err}");
            return;
        }
        if clear_source
            && source.is_valid()
            && let Err(err) = transport::delete_http(&source, source_rev).await
        {
            leptos::logging::warn!("background source draft clear failed: {err}");
        }
    });
}

pub fn delete_server_draft_bg(target: DraftSyncTarget, expected_revision: Option<i64>) {
    if !target.is_valid() {
        return;
    }
    spawn_local(async move {
        if let Err(err) = transport::delete_http(&target, expected_revision).await {
            leptos::logging::warn!("background draft delete failed: {err}");
        }
    });
}

async fn put_with_conflict_retries(
    target: &DraftSyncTarget,
    snapshot: DraftSnapshot,
    mut expected_revision: Option<i64>,
    label: &str,
) {
    let normalized = snapshot.normalized();
    for attempt in 0..=MAX_CONFLICT_RETRIES {
        let request = build_put_request(target, &normalized, expected_revision);
        match transport::save_http(target.project_id.as_deref(), &request).await {
            Ok(PutServerDraftOutcome::Saved(_)) => return,
            Ok(PutServerDraftOutcome::Conflict(conflict)) if attempt < MAX_CONFLICT_RETRIES => {
                expected_revision = conflict.revision;
            }
            Ok(PutServerDraftOutcome::Conflict(_)) => {
                leptos::logging::warn!("{label} conflict retries exhausted");
                return;
            }
            Err(err) => {
                leptos::logging::warn!("{label} save failed: {err}");
                return;
            }
        }
    }
}

async fn merge_and_put_http(
    target: &DraftSyncTarget,
    incoming: &DraftSnapshot,
    prepend_body: bool,
    label: &str,
) -> Result<(), String> {
    let (existing_snap, mut expected_rev) = match transport::fetch_http(target).await {
        Ok(resp) => (
            resp.draft
                .as_ref()
                .map(DraftSnapshot::from_dto)
                .unwrap_or_default(),
            Some(resp.revision.unwrap_or(0)),
        ),
        Err(err) => return Err(format!("{label} target read failed: {err}")),
    };
    let mut merged = merge_draft_snapshots(&existing_snap, incoming, prepend_body);
    for attempt in 0..=MAX_CONFLICT_RETRIES {
        let request = build_put_request(target, &merged, expected_rev);
        match transport::save_http(target.project_id.as_deref(), &request).await {
            Ok(PutServerDraftOutcome::Saved(_)) => return Ok(()),
            Ok(PutServerDraftOutcome::Conflict(conflict)) if attempt < MAX_CONFLICT_RETRIES => {
                let current = conflict
                    .draft
                    .as_ref()
                    .map(DraftSnapshot::from_dto)
                    .unwrap_or_default();
                merged = merge_draft_snapshots(&current, incoming, prepend_body);
                expected_rev = Some(conflict.revision.unwrap_or(0));
            }
            Ok(PutServerDraftOutcome::Conflict(_)) => {
                return Err(format!("{label} conflict retries exhausted"));
            }
            Err(err) => return Err(format!("{label} failed: {err}")),
        }
    }
    Err(format!("{label} conflict retries exhausted"))
}
