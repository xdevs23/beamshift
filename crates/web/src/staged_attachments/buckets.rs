// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};

use beamshift_contracts::ManagerAttachmentUploadResponse;

use crate::attachments::UploadProgressHealth;
use crate::chat_role::ChatScope;
use crate::client_state::{ChatDraftKey, PersistedStagedAttachment};

use super::upload_queue::UploadQueue;
use super::{
    AttachmentPreviewUrl, MISSING_SERVER_FILE_MESSAGE, PendingStagedAttachment,
    StagedAttachmentEndpoint, StagedAttachmentStatus, build_ready_server_attachment,
    build_restored_staged_attachment, prepend_restored_attachments,
};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AttachmentBucketKey {
    Single,
    Chat(ChatDraftKey),
    DetachedMaterialization {
        project_id: Option<String>,
        attempt: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ServerAttachmentCheck {
    pub bucket: AttachmentBucketKey,
    pub local_id: u64,
    pub scope_id: Option<String>,
    pub server_id: String,
    pub url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BucketMode {
    PersistentSingle,
    PersistentChat,
}

#[derive(Debug, Default)]
pub(super) struct BucketMutationEffects {
    pub abort_local_ids: Vec<u64>,
    pub release_source_ids: Vec<u64>,
    pub revoke_blob_urls: Vec<String>,
    pub delete_server_urls: Vec<String>,
    pub verify_server_items: Vec<ServerAttachmentCheck>,
    pub active_items_changed: bool,
}

pub(super) struct FinishUploadOutcome {
    pub effects: BucketMutationEffects,
    pub attached: bool,
    pub failed: bool,
    pub is_active: bool,
}

pub(super) struct StagedAttachmentBucketStore {
    mode: BucketMode,
    endpoint: StagedAttachmentEndpoint,
    active_bucket: Option<AttachmentBucketKey>,
    buckets: HashMap<AttachmentBucketKey, Vec<PendingStagedAttachment>>,
    pending_upload_bucket: HashMap<u64, AttachmentBucketKey>,
    upload_queue: UploadQueue,
    next_id: u64,
}

impl StagedAttachmentBucketStore {
    pub(super) fn new_persistent_single(endpoint: StagedAttachmentEndpoint) -> Self {
        Self {
            mode: BucketMode::PersistentSingle,
            endpoint,
            active_bucket: Some(AttachmentBucketKey::Single),
            buckets: HashMap::new(),
            pending_upload_bucket: HashMap::new(),
            upload_queue: UploadQueue::default(),
            next_id: 0,
        }
    }

    pub(super) fn new_persistent_chat(endpoint: StagedAttachmentEndpoint) -> Self {
        Self {
            mode: BucketMode::PersistentChat,
            endpoint,
            active_bucket: None,
            buckets: HashMap::new(),
            pending_upload_bucket: HashMap::new(),
            upload_queue: UploadQueue::default(),
            next_id: 0,
        }
    }

    pub(super) fn active_items(&self) -> &[PendingStagedAttachment] {
        self.active_bucket
            .as_ref()
            .and_then(|key| self.buckets.get(key))
            .map_or(&[], Vec::as_slice)
    }

    pub(super) fn has_active_bucket(&self) -> bool {
        self.active_bucket.is_some()
    }

    pub(super) fn has_any_for_bucket(&self, bucket: &AttachmentBucketKey) -> bool {
        self.buckets
            .get(bucket)
            .is_some_and(|list| !list.is_empty())
    }

    pub(super) fn server_checks_for_bucket(
        &self,
        bucket: &AttachmentBucketKey,
    ) -> Vec<ServerAttachmentCheck> {
        let Some(preview_fn) = self.endpoint.preview else {
            return Vec::new();
        };
        let Some(items) = self.buckets.get(bucket) else {
            return Vec::new();
        };
        let mut checks = Vec::new();
        collect_server_checks(preview_fn, bucket, items, &mut checks);
        checks
    }

    pub(super) fn server_check_for_active_preview(
        &self,
        local_id: u64,
    ) -> Option<ServerAttachmentCheck> {
        let bucket = self.active_bucket.as_ref()?;
        let items = self.buckets.get(bucket)?;
        let item = items.iter().find(|entry| entry.local_id == local_id)?;
        let AttachmentPreviewUrl::Server(url) = item.preview_url.as_ref()? else {
            return None;
        };
        let (scope_id, server_id) = item.status.server_target()?;
        if server_id.is_empty() {
            return None;
        }
        Some(ServerAttachmentCheck {
            bucket: bucket.clone(),
            local_id,
            scope_id: scope_id.map(str::to_owned),
            server_id: server_id.to_owned(),
            url: url.clone(),
        })
    }

    pub(super) fn mark_server_attachment_missing(
        &mut self,
        bucket: &AttachmentBucketKey,
        local_id: u64,
        scope_id: Option<&str>,
        server_id: &str,
    ) -> Option<BucketMutationEffects> {
        let list = self.buckets.get_mut(bucket)?;
        let item = list.iter_mut().find(|entry| {
            entry.local_id == local_id
                && entry.status.server_target() == Some((scope_id, server_id))
        })?;
        item.status = StagedAttachmentStatus::Failed {
            message: String::from(MISSING_SERVER_FILE_MESSAGE),
        };
        Some(BucketMutationEffects {
            active_items_changed: self.active_bucket.as_ref() == Some(bucket),
            ..BucketMutationEffects::default()
        })
    }

    pub(super) fn switch_bucket(
        &mut self,
        next: Option<AttachmentBucketKey>,
    ) -> BucketMutationEffects {
        if self.active_bucket == next {
            return BucketMutationEffects::default();
        }
        self.active_bucket = next;
        BucketMutationEffects {
            active_items_changed: true,
            ..BucketMutationEffects::default()
        }
    }

    pub(super) fn queue_upload(
        &mut self,
        file_name: String,
        size_bytes: u64,
        raw_size: f64,
        is_image: bool,
        preview_url: Option<AttachmentPreviewUrl>,
    ) -> Option<(u64, BucketMutationEffects)> {
        let bucket = self.active_bucket.clone()?;
        let local_id = self.alloc_local_id()?;
        self.buckets
            .entry(bucket.clone())
            .or_default()
            .push(PendingStagedAttachment {
                local_id,
                file_name,
                size_bytes,
                is_image,
                preview_url,
                status: StagedAttachmentStatus::Queued {
                    bytes_total: raw_size,
                },
            });
        drop(self.pending_upload_bucket.insert(local_id, bucket));
        self.upload_queue.push_back(local_id);
        Some((
            local_id,
            BucketMutationEffects {
                active_items_changed: true,
                ..BucketMutationEffects::default()
            },
        ))
    }

    pub(super) fn start_next_upload(&mut self) -> Option<(u64, BucketMutationEffects)> {
        let local_id = self.upload_queue.activate_next()?;
        let bucket = self.pending_upload_bucket.get(&local_id);
        let queued_item = bucket
            .and_then(|key| self.buckets.get_mut(key))
            .and_then(|list| list.iter_mut().find(|entry| entry.local_id == local_id));
        if let Some(item) = queued_item
            && let StagedAttachmentStatus::Queued { bytes_total } = item.status
        {
            item.status = StagedAttachmentStatus::Uploading {
                bytes_sent: 0.0,
                bytes_total,
                health: UploadProgressHealth::Active,
            };
        }
        Some((
            local_id,
            BucketMutationEffects {
                active_items_changed: bucket.is_some() && self.active_bucket.as_ref() == bucket,
                ..BucketMutationEffects::default()
            },
        ))
    }

    pub(super) fn requeue_upload(
        &mut self,
        local_id: u64,
        raw_size: f64,
    ) -> Option<BucketMutationEffects> {
        let bucket = self.active_bucket.clone()?;
        let item = self
            .buckets
            .get_mut(&bucket)?
            .iter_mut()
            .find(|entry| entry.local_id == local_id)?;
        if !item.status.is_stalled() && !item.status.is_failed() {
            return None;
        }
        item.status = StagedAttachmentStatus::Queued {
            bytes_total: raw_size,
        };
        drop(self.pending_upload_bucket.insert(local_id, bucket));
        self.upload_queue.push_front(local_id);
        Some(BucketMutationEffects {
            active_items_changed: true,
            ..BucketMutationEffects::default()
        })
    }

    pub(super) fn update_health(
        &mut self,
        local_id: u64,
        next_health: UploadProgressHealth,
    ) -> BucketMutationEffects {
        let Some(bucket) = self.pending_upload_bucket.get(&local_id) else {
            return BucketMutationEffects::default();
        };
        let mut updated = false;
        if let Some(list) = self.buckets.get_mut(bucket)
            && let Some(item) = list.iter_mut().find(|entry| entry.local_id == local_id)
            && let StagedAttachmentStatus::Uploading { health, .. } = &mut item.status
            && *health != next_health
        {
            *health = next_health;
            updated = true;
        }
        BucketMutationEffects {
            active_items_changed: updated && self.active_bucket.as_ref() == Some(bucket),
            ..BucketMutationEffects::default()
        }
    }

    pub(super) fn update_progress(
        &mut self,
        local_id: u64,
        loaded: f64,
        total: f64,
    ) -> BucketMutationEffects {
        let Some(bucket) = self.pending_upload_bucket.get(&local_id).cloned() else {
            return BucketMutationEffects::default();
        };
        let mut updated = false;
        if let Some(list) = self.buckets.get_mut(&bucket)
            && let Some(item) = list.iter_mut().find(|entry| entry.local_id == local_id)
            && let StagedAttachmentStatus::Uploading {
                bytes_sent,
                bytes_total,
                ..
            } = &mut item.status
        {
            let safe_total = total.max(*bytes_total).max(loaded);
            *bytes_sent = loaded.clamp(0.0, safe_total);
            *bytes_total = safe_total;
            updated = true;
        }
        BucketMutationEffects {
            active_items_changed: updated && self.active_bucket.as_ref() == Some(&bucket),
            ..BucketMutationEffects::default()
        }
    }

    pub(super) fn finish_upload(
        &mut self,
        local_id: u64,
        upload_scope_id: Option<&str>,
        outcome: Result<ManagerAttachmentUploadResponse, String>,
    ) -> FinishUploadOutcome {
        let mut effects = BucketMutationEffects::default();
        let Some(bucket) = self.release_upload(local_id) else {
            if let Ok(resp) = outcome {
                effects
                    .delete_server_urls
                    .push((self.endpoint.delete)(upload_scope_id, &resp.id));
            }
            return FinishUploadOutcome {
                effects,
                attached: false,
                failed: false,
                is_active: false,
            };
        };
        let is_active = self.active_bucket.as_ref() == Some(&bucket);
        match outcome {
            Ok(resp) => {
                effects.release_source_ids.push(local_id);
                let mut attached = false;
                if let Some(list) = self.buckets.get_mut(&bucket)
                    && let Some(item) = list.iter_mut().find(|entry| entry.local_id == local_id)
                {
                    item.size_bytes = resp.size_bytes;
                    item.status = StagedAttachmentStatus::Ready {
                        scope_id: upload_scope_id.map(str::to_owned),
                        server_id: resp.id.clone(),
                        server_name: resp.name,
                    };
                    attached = true;
                }
                if attached {
                    effects.active_items_changed = is_active;
                } else {
                    effects
                        .delete_server_urls
                        .push((self.endpoint.delete)(upload_scope_id, &resp.id));
                }
                FinishUploadOutcome {
                    effects,
                    attached,
                    failed: false,
                    is_active,
                }
            }
            Err(message) => {
                let mut failed = false;
                if let Some(list) = self.buckets.get_mut(&bucket)
                    && let Some(item) = list.iter_mut().find(|entry| entry.local_id == local_id)
                {
                    item.status = StagedAttachmentStatus::Failed { message };
                    failed = true;
                }
                effects.active_items_changed = failed && is_active;
                FinishUploadOutcome {
                    effects,
                    attached: false,
                    failed,
                    is_active,
                }
            }
        }
    }

    pub(super) fn remove_from_active(&mut self, local_id: u64) -> BucketMutationEffects {
        let mut effects = BucketMutationEffects::default();
        if self.release_upload(local_id).is_some() {
            effects.abort_local_ids.push(local_id);
        }
        let Some(bucket) = self.active_bucket.clone() else {
            return effects;
        };
        let removed = self.buckets.get_mut(&bucket).and_then(|list| {
            let pos = list.iter().position(|item| item.local_id == local_id)?;
            Some(list.remove(pos))
        });
        if self.buckets.get(&bucket).is_some_and(Vec::is_empty) {
            drop(self.buckets.remove(&bucket));
        }
        if let Some(item) = removed {
            release_local_file(&item, &mut effects);
            collect_server_delete(self.endpoint.delete, &item, &mut effects.delete_server_urls);
            effects.active_items_changed = true;
        }
        effects
    }

    pub(super) fn take_ready_for_send(
        &mut self,
    ) -> (Vec<PendingStagedAttachment>, BucketMutationEffects) {
        let mut effects = BucketMutationEffects::default();
        let Some(bucket) = self.active_bucket.clone() else {
            return (Vec::new(), effects);
        };
        let mut taken = Vec::new();
        if let Some(list) = self.buckets.get_mut(&bucket) {
            let mut remaining = Vec::with_capacity(list.len());
            for item in list.drain(..) {
                if item.status.is_ready() {
                    taken.push(item);
                } else {
                    remaining.push(item);
                }
            }
            *list = remaining;
        }
        if self.buckets.get(&bucket).is_some_and(Vec::is_empty) {
            drop(self.buckets.remove(&bucket));
        }
        if !taken.is_empty() {
            effects.active_items_changed = true;
        }
        (taken, effects)
    }

    pub(super) fn restore_after_failed_send_for(
        &mut self,
        target: &AttachmentBucketKey,
        restored: Vec<PendingStagedAttachment>,
    ) -> BucketMutationEffects {
        if restored.is_empty() {
            return BucketMutationEffects::default();
        }
        let list = self.buckets.entry(target.clone()).or_default();
        prepend_restored_attachments(list, restored);
        BucketMutationEffects {
            active_items_changed: self.active_bucket.as_ref() == Some(target),
            ..BucketMutationEffects::default()
        }
    }

    pub(super) fn prepend_server_attachments_for(
        &mut self,
        target: &AttachmentBucketKey,
        scope_id: Option<&str>,
        attachments: Vec<ManagerAttachmentUploadResponse>,
    ) -> BucketMutationEffects {
        if attachments.is_empty() {
            return BucketMutationEffects::default();
        }
        let mut effects = BucketMutationEffects::default();
        let mut built = Vec::with_capacity(attachments.len());
        for attachment in attachments {
            if let Some(local_id) = self.alloc_local_id() {
                built.push(build_ready_server_attachment(
                    local_id,
                    scope_id,
                    attachment,
                    self.endpoint.preview,
                ));
            } else {
                effects
                    .delete_server_urls
                    .push((self.endpoint.delete)(scope_id, &attachment.id));
            }
        }
        if built.is_empty() {
            return effects;
        }
        let list = self.buckets.entry(target.clone()).or_default();
        prepend_restored_attachments(list, built);
        effects.active_items_changed = self.active_bucket.as_ref() == Some(target);
        effects
    }

    pub(super) fn migrate_bucket(
        &mut self,
        from: &ChatDraftKey,
        to: &ChatDraftKey,
        clear_from: bool,
        activate_to: bool,
    ) -> BucketMutationEffects {
        let mut effects = BucketMutationEffects::default();
        let from_key = AttachmentBucketKey::Chat(from.clone());
        let to_key = AttachmentBucketKey::Chat(to.clone());
        if !clear_from {
            if activate_to {
                self.active_bucket = Some(to_key);
                effects.active_items_changed = true;
            }
            return effects;
        }

        let live_from = self.buckets.remove(&from_key);
        self.reparent_pending_uploads(&from_key, &to_key);
        if let Some(migrated_items) = live_from
            && !migrated_items.is_empty()
        {
            let target_list = self.buckets.entry(to_key.clone()).or_default();
            prepend_restored_attachments(target_list, migrated_items);
        }

        if activate_to {
            self.active_bucket = Some(to_key);
            effects.active_items_changed = true;
        } else if self.active_bucket.as_ref() == Some(&to_key)
            || self.active_bucket.as_ref() == Some(&from_key)
        {
            effects.active_items_changed = true;
        }
        effects
    }

    pub(super) fn park_bucket_for_materialization(
        &mut self,
        from: &ChatDraftKey,
        attempt: u64,
    ) -> (Vec<PersistedStagedAttachment>, BucketMutationEffects) {
        let mut effects = BucketMutationEffects::default();
        let from_key = AttachmentBucketKey::Chat(from.clone());
        let detached_key = AttachmentBucketKey::DetachedMaterialization {
            project_id: from.project_id.clone(),
            attempt,
        };
        let live_from = self.buckets.remove(&from_key);
        self.reparent_pending_uploads(&from_key, &detached_key);
        let parked_items = live_from.unwrap_or_default();
        let persisted = ready_persisted_items(&parked_items);
        if !parked_items.is_empty() {
            drop(self.buckets.insert(detached_key, parked_items));
        }
        if self.active_bucket.as_ref() == Some(&from_key) {
            effects.active_items_changed = true;
        }
        (persisted, effects)
    }

    pub(super) fn migrate_detached_materialization_bucket(
        &mut self,
        project_id: Option<&str>,
        attempt: u64,
        to: &ChatDraftKey,
        fallback_detached: &[PersistedStagedAttachment],
    ) -> BucketMutationEffects {
        let mut effects = BucketMutationEffects::default();
        let detached_key = AttachmentBucketKey::DetachedMaterialization {
            project_id: project_id.map(str::to_owned),
            attempt,
        };
        let to_key = AttachmentBucketKey::Chat(to.clone());
        let live_detached = self.buckets.remove(&detached_key);
        self.reparent_pending_uploads(&detached_key, &to_key);
        let migrated_items = match live_detached {
            Some(items) => items,
            None => self.restore_persisted_list(fallback_detached.to_vec()),
        };
        if !migrated_items.is_empty() {
            let target_list = self.buckets.entry(to_key.clone()).or_default();
            prepend_restored_attachments(target_list, migrated_items);
            if self.active_bucket.as_ref() == Some(&to_key) {
                effects.active_items_changed = true;
            }
        }
        effects
    }

    pub(super) fn discard_detached_materialization_bucket(
        &mut self,
        project_id: Option<&str>,
        attempt: u64,
        fallback_detached: &[PersistedStagedAttachment],
    ) -> BucketMutationEffects {
        let detached_key = AttachmentBucketKey::DetachedMaterialization {
            project_id: project_id.map(str::to_owned),
            attempt,
        };
        self.delete_bucket_key(&detached_key, fallback_detached.to_vec())
    }

    pub(super) fn delete_bucket(&mut self, target: &ChatDraftKey) -> BucketMutationEffects {
        let target_key = AttachmentBucketKey::Chat(target.clone());
        self.delete_bucket_key(&target_key, Vec::new())
    }

    fn delete_bucket_key(
        &mut self,
        target_key: &AttachmentBucketKey,
        persisted_on_disk: Vec<PersistedStagedAttachment>,
    ) -> BucketMutationEffects {
        let mut effects = BucketMutationEffects {
            abort_local_ids: self.release_uploads_where(|key| key == target_key),
            ..BucketMutationEffects::default()
        };
        let mut deleted_targets = HashSet::new();
        if let Some(removed) = self.buckets.remove(target_key) {
            for item in removed {
                release_local_file(&item, &mut effects);
                if let Some((scope_id, server_id)) = item.status.server_target()
                    && deleted_targets.insert((scope_id.map(str::to_owned), server_id.to_owned()))
                {
                    effects
                        .delete_server_urls
                        .push((self.endpoint.delete)(scope_id, server_id));
                }
            }
        }
        for persisted in persisted_on_disk {
            if persisted.is_valid()
                && deleted_targets.insert((persisted.scope_id.clone(), persisted.server_id.clone()))
            {
                effects.delete_server_urls.push((self.endpoint.delete)(
                    persisted.scope_id.as_deref(),
                    &persisted.server_id,
                ));
            }
        }
        if self.active_bucket.as_ref() == Some(target_key) {
            effects.active_items_changed = true;
        }
        effects
    }

    pub(super) fn hydrate_server_attachments(
        &mut self,
        target: &AttachmentBucketKey,
        scope_id: Option<&str>,
        attachments: Vec<ManagerAttachmentUploadResponse>,
    ) -> BucketMutationEffects {
        let mut effects = BucketMutationEffects::default();
        let current_ids: Vec<String> = self
            .buckets
            .get(target)
            .map(|list| {
                list.iter()
                    .filter_map(|item| item.status.server_id().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let incoming_ids: Vec<&str> = attachments.iter().map(|att| att.id.as_str()).collect();
        if current_ids.len() == incoming_ids.len()
            && current_ids
                .iter()
                .zip(incoming_ids.iter())
                .all(|(left, right)| left.as_str() == *right)
        {
            return effects;
        }
        let mut next_items = Vec::new();
        if let Some(existing) = self.buckets.remove(target) {
            for item in existing {
                if item.status.is_uploading() {
                    next_items.push(item);
                } else {
                    release_local_file(&item, &mut effects);
                }
            }
        }
        let mut seen = HashSet::new();
        for att in attachments {
            if att.id.is_empty() || !seen.insert(att.id.clone()) {
                continue;
            }
            let Some(local_id) = self.alloc_local_id() else {
                break;
            };
            next_items.push(build_ready_server_attachment(
                local_id,
                scope_id,
                att,
                self.endpoint.preview,
            ));
        }
        if !next_items.is_empty() {
            drop(self.buckets.insert(target.clone(), next_items));
        }
        if self.active_bucket.as_ref() == Some(target) {
            effects.active_items_changed = true;
        }
        effects
    }

    pub(super) fn reset_for_project_switch(
        &mut self,
        next_scope: Option<&ChatScope>,
    ) -> BucketMutationEffects {
        match self.mode {
            BucketMode::PersistentSingle => self.reset_single_for_project_switch(next_scope),
            BucketMode::PersistentChat => self.reset_persistent_for_project_switch(next_scope),
        }
    }

    pub(super) fn cleanup_on_unmount(&mut self) -> BucketMutationEffects {
        let mut effects = BucketMutationEffects {
            abort_local_ids: self.release_uploads_where(|_| true),
            ..BucketMutationEffects::default()
        };
        for (_, items) in self.buckets.drain() {
            for item in items {
                release_local_file(&item, &mut effects);
            }
        }
        self.active_bucket = None;
        effects.active_items_changed = true;
        effects
    }

    fn reset_single_for_project_switch(
        &mut self,
        next_scope: Option<&ChatScope>,
    ) -> BucketMutationEffects {
        let mut effects = BucketMutationEffects {
            abort_local_ids: self.release_uploads_where(|_| true),
            ..BucketMutationEffects::default()
        };
        let delete_url = self.endpoint.delete;
        if let Some(list) = self.buckets.get_mut(&AttachmentBucketKey::Single) {
            let mut keep = Vec::new();
            for item in list.drain(..) {
                if let Some(scope) = next_scope
                    && item
                        .status
                        .server_target()
                        .is_some_and(|(item_scope, _)| item_scope == scope.project_id())
                {
                    keep.push(item);
                } else {
                    release_local_file(&item, &mut effects);
                    collect_server_delete(delete_url, &item, &mut effects.delete_server_urls);
                }
            }
            *list = keep;
        }
        if self
            .buckets
            .get(&AttachmentBucketKey::Single)
            .is_some_and(Vec::is_empty)
        {
            drop(self.buckets.remove(&AttachmentBucketKey::Single));
        }
        effects.active_items_changed = true;
        effects
    }

    fn reset_persistent_for_project_switch(
        &mut self,
        next_scope: Option<&ChatScope>,
    ) -> BucketMutationEffects {
        let mut effects = BucketMutationEffects::default();
        let evicted_keys: Vec<AttachmentBucketKey> = self
            .buckets
            .keys()
            .filter(|key| !bucket_matches_scope(key, next_scope))
            .cloned()
            .collect();
        effects.abort_local_ids =
            self.release_uploads_where(|key| !bucket_matches_scope(key, next_scope));
        for key in evicted_keys {
            if let Some(items) = self.buckets.remove(&key) {
                for item in items {
                    release_local_file(&item, &mut effects);
                }
            }
        }
        if self
            .active_bucket
            .as_ref()
            .is_some_and(|key| !bucket_matches_scope(key, next_scope))
        {
            self.active_bucket = None;
            effects.active_items_changed = true;
        }
        effects
    }

    fn restore_persisted_list(
        &mut self,
        persisted: Vec<PersistedStagedAttachment>,
    ) -> Vec<PendingStagedAttachment> {
        let mut restored = Vec::with_capacity(persisted.len());
        for entry in persisted {
            if !entry.is_valid() {
                continue;
            }
            let Some(local_id) = self.alloc_local_id() else {
                break;
            };
            restored.push(build_restored_staged_attachment(
                local_id,
                entry,
                self.endpoint.preview,
            ));
        }
        restored
    }

    fn alloc_local_id(&mut self) -> Option<u64> {
        let next = self.next_id.checked_add(1)?;
        self.next_id = next;
        Some(next)
    }

    fn release_upload(&mut self, local_id: u64) -> Option<AttachmentBucketKey> {
        self.upload_queue.release(local_id);
        self.pending_upload_bucket.remove(&local_id)
    }

    fn release_uploads_where(
        &mut self,
        is_released: impl Fn(&AttachmentBucketKey) -> bool,
    ) -> Vec<u64> {
        let released: Vec<u64> = self
            .pending_upload_bucket
            .iter()
            .filter_map(|(&local_id, key)| is_released(key).then_some(local_id))
            .collect();
        for local_id in &released {
            drop(self.release_upload(*local_id));
        }
        released
    }

    fn reparent_pending_uploads(&mut self, from: &AttachmentBucketKey, to: &AttachmentBucketKey) {
        for bucket in self.pending_upload_bucket.values_mut() {
            if bucket == from {
                bucket.clone_from(to);
            }
        }
    }
}

fn collect_server_delete(
    delete_url: fn(Option<&str>, &str) -> String,
    item: &PendingStagedAttachment,
    out: &mut Vec<String>,
) {
    if let Some((scope_id, server_id)) = item.status.server_target() {
        out.push(delete_url(scope_id, server_id));
    }
}

fn collect_server_checks(
    preview_fn: fn(Option<&str>, &str) -> String,
    bucket: &AttachmentBucketKey,
    items: &[PendingStagedAttachment],
    out: &mut Vec<ServerAttachmentCheck>,
) {
    for item in items {
        if let Some((scope_id, server_id)) = item.status.server_target()
            && !server_id.is_empty()
        {
            out.push(ServerAttachmentCheck {
                bucket: bucket.clone(),
                local_id: item.local_id,
                scope_id: scope_id.map(str::to_owned),
                server_id: server_id.to_owned(),
                url: preview_fn(scope_id, server_id),
            });
        }
    }
}

fn bucket_matches_scope(key: &AttachmentBucketKey, scope: Option<&ChatScope>) -> bool {
    let Some(scope) = scope else {
        return false;
    };
    match key {
        AttachmentBucketKey::Single => false,
        AttachmentBucketKey::Chat(chat) => chat.project_id.as_deref() == scope.project_id(),
        AttachmentBucketKey::DetachedMaterialization {
            project_id: bucket_pid,
            ..
        } => bucket_pid.as_deref() == scope.project_id(),
    }
}

fn release_local_file(item: &PendingStagedAttachment, effects: &mut BucketMutationEffects) {
    effects.release_source_ids.push(item.local_id);
    if let Some(AttachmentPreviewUrl::ObjectBlob(url)) = &item.preview_url {
        effects.revoke_blob_urls.push(url.clone());
    }
}

pub(super) fn ready_persisted_items(
    items: &[PendingStagedAttachment],
) -> Vec<PersistedStagedAttachment> {
    items
        .iter()
        .filter_map(PendingStagedAttachment::to_persisted)
        .collect()
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::ManagerAttachmentUploadResponse;

    use crate::attachments::UploadProgressHealth;
    use crate::chat_role::ChatSurfaceRole;
    use crate::client_state::ChatDraftKey;

    use super::{AttachmentBucketKey, StagedAttachmentBucketStore};
    use crate::staged_attachments::{
        AttachmentPreviewUrl, StagedAttachmentEndpoint, StagedAttachmentStatus,
    };

    fn test_upload_url(scope: Option<&str>) -> String {
        format!(
            "/api/projects/{}/manager/attachments",
            scope.unwrap_or_default()
        )
    }

    fn test_delete_url(scope: Option<&str>, id: &str) -> String {
        format!(
            "/api/projects/{}/manager/attachments/{id}",
            scope.unwrap_or_default()
        )
    }

    fn test_preview_url(scope: Option<&str>, id: &str) -> String {
        format!(
            "/api/projects/{}/manager/attachments/{id}",
            scope.unwrap_or_default()
        )
    }

    const TEST_ENDPOINT: StagedAttachmentEndpoint = StagedAttachmentEndpoint {
        upload: test_upload_url,
        delete: test_delete_url,
        preview: Some(test_preview_url),
    };

    fn chat_key(project_id: &str, conversation_id: Option<i64>) -> ChatDraftKey {
        ChatDraftKey::new(ChatSurfaceRole::Manager, Some(project_id), conversation_id)
    }

    #[test]
    fn switching_chats_isolates_attachments_and_restores_chat_a_with_live_blob()
    -> Result<(), &'static str> {
        let mut store = StagedAttachmentBucketStore::new_persistent_chat(TEST_ENDPOINT);
        let chat_a = chat_key("proj-1", Some(1));
        let chat_b = chat_key("proj-1", Some(2));

        let sw_a = store.switch_bucket(Some(AttachmentBucketKey::Chat(chat_a.clone())));
        assert!(sw_a.active_items_changed);
        assert!(store.active_items().is_empty());

        let (local_id, begin_fx) = store
            .queue_upload(
                String::from("shot.png"),
                1024,
                1024.0,
                true,
                Some(AttachmentPreviewUrl::ObjectBlob(String::from(
                    "blob:chat-a-shot",
                ))),
            )
            .ok_or("upload should begin for active chat A")?;
        assert!(begin_fx.active_items_changed);
        assert_eq!(store.active_items().len(), 1);

        let done = store.finish_upload(
            local_id,
            Some("proj-1"),
            Ok(ManagerAttachmentUploadResponse {
                id: String::from("srv-1"),
                name: String::from("shot.png"),
                size_bytes: 1024,
            }),
        );
        assert!(done.attached);
        assert!(done.is_active);
        assert!(done.effects.active_items_changed);

        let sw_b = store.switch_bucket(Some(AttachmentBucketKey::Chat(chat_b)));
        assert!(sw_b.active_items_changed);
        assert!(sw_b.delete_server_urls.is_empty());
        assert!(sw_b.revoke_blob_urls.is_empty());
        assert!(store.active_items().is_empty());

        let sw_back = store.switch_bucket(Some(AttachmentBucketKey::Chat(chat_a)));
        assert!(sw_back.active_items_changed);
        assert_eq!(store.active_items().len(), 1);
        assert_eq!(store.active_items()[0].file_name, "shot.png");
        assert_eq!(
            store.active_items()[0].preview_url,
            Some(AttachmentPreviewUrl::ObjectBlob(String::from(
                "blob:chat-a-shot"
            )))
        );
        Ok(())
    }

    #[test]
    fn in_flight_upload_finishing_for_chat_a_while_viewing_chat_b_does_not_leak()
    -> Result<(), &'static str> {
        let mut store = StagedAttachmentBucketStore::new_persistent_chat(TEST_ENDPOINT);
        let chat_a = chat_key("proj-1", Some(1));
        let chat_b = chat_key("proj-1", Some(2));

        drop(store.switch_bucket(Some(AttachmentBucketKey::Chat(chat_a.clone()))));
        let (local_id, _) = store
            .queue_upload(
                String::from("delayed.png"),
                2048,
                2048.0,
                true,
                Some(AttachmentPreviewUrl::ObjectBlob(String::from("blob:a"))),
            )
            .ok_or("upload should begin")?;

        drop(store.switch_bucket(Some(AttachmentBucketKey::Chat(chat_b))));
        assert!(store.active_items().is_empty());

        let progress = store.update_progress(local_id, 1024.0, 2048.0);
        assert!(!progress.active_items_changed);
        assert!(store.active_items().is_empty());

        let done = store.finish_upload(
            local_id,
            Some("proj-1"),
            Ok(ManagerAttachmentUploadResponse {
                id: String::from("srv-delayed"),
                name: String::from("delayed.png"),
                size_bytes: 2048,
            }),
        );
        assert!(done.attached);
        assert!(!done.is_active);
        assert!(!done.effects.active_items_changed);
        assert!(store.active_items().is_empty());

        drop(store.switch_bucket(Some(AttachmentBucketKey::Chat(chat_a))));
        assert_eq!(store.active_items().len(), 1);
        assert!(store.active_items()[0].status.is_ready());
        assert_eq!(
            store.active_items()[0].status.server_id(),
            Some("srv-delayed")
        );
        Ok(())
    }

    #[test]
    fn unmount_and_project_switch_preserve_ready_server_files_and_hydrate_from_server()
    -> Result<(), &'static str> {
        let mut store = StagedAttachmentBucketStore::new_persistent_chat(TEST_ENDPOINT);
        let chat_a = chat_key("proj-1", Some(1));
        let bucket_a = AttachmentBucketKey::Chat(chat_a.clone());

        drop(store.switch_bucket(Some(bucket_a.clone())));
        let (ready_id, _) = store
            .queue_upload(
                String::from("ready.png"),
                512,
                512.0,
                true,
                Some(AttachmentPreviewUrl::ObjectBlob(String::from("blob:ready"))),
            )
            .ok_or("upload should begin")?;
        drop(store.finish_upload(
            ready_id,
            Some("proj-1"),
            Ok(ManagerAttachmentUploadResponse {
                id: String::from("srv-ready"),
                name: String::from("ready.png"),
                size_bytes: 512,
            }),
        ));
        let (inflight_id, _) = store
            .queue_upload(
                String::from("pending.png"),
                999,
                999.0,
                true,
                Some(AttachmentPreviewUrl::ObjectBlob(String::from(
                    "blob:pending",
                ))),
            )
            .ok_or("second upload should begin")?;

        let reset_fx = store.reset_for_project_switch(Some(&crate::chat_role::ChatScope::Project(
            String::from("proj-2"),
        )));
        assert_eq!(reset_fx.abort_local_ids, vec![inflight_id]);
        assert_eq!(reset_fx.revoke_blob_urls.len(), 2);
        assert!(reset_fx.delete_server_urls.is_empty());
        assert!(store.active_items().is_empty());

        drop(store.switch_bucket(Some(bucket_a.clone())));
        let hydrate_fx = store.hydrate_server_attachments(
            &bucket_a,
            Some("proj-1"),
            vec![ManagerAttachmentUploadResponse {
                id: String::from("srv-ready"),
                name: String::from("ready.png"),
                size_bytes: 512,
            }],
        );
        assert!(hydrate_fx.active_items_changed);
        assert_eq!(store.active_items().len(), 1);
        assert_eq!(
            store.active_items()[0].preview_url,
            Some(AttachmentPreviewUrl::Server(String::from(
                "/api/projects/proj-1/manager/attachments/srv-ready"
            )))
        );

        let unmount_fx = store.cleanup_on_unmount();
        assert!(unmount_fx.delete_server_urls.is_empty());
        assert!(unmount_fx.revoke_blob_urls.is_empty());
        Ok(())
    }

    #[test]
    fn explicit_remove_delete_bucket_and_send_clear_server_files() -> Result<(), &'static str> {
        let mut store = StagedAttachmentBucketStore::new_persistent_chat(TEST_ENDPOINT);
        let chat_a = chat_key("proj-1", Some(1));
        let chat_b = chat_key("proj-1", Some(2));

        drop(store.switch_bucket(Some(AttachmentBucketKey::Chat(chat_a.clone()))));
        let (id_a, _) = store
            .queue_upload(
                String::from("a.png"),
                100,
                100.0,
                true,
                Some(AttachmentPreviewUrl::ObjectBlob(String::from("blob:a"))),
            )
            .ok_or("upload a")?;
        drop(store.finish_upload(
            id_a,
            Some("proj-1"),
            Ok(ManagerAttachmentUploadResponse {
                id: String::from("srv-a"),
                name: String::from("a.png"),
                size_bytes: 100,
            }),
        ));

        let remove_fx = store.remove_from_active(id_a);
        assert_eq!(remove_fx.revoke_blob_urls, vec!["blob:a"]);
        assert_eq!(
            remove_fx.delete_server_urls,
            vec!["/api/projects/proj-1/manager/attachments/srv-a"]
        );
        assert!(store.active_items().is_empty());

        let (id_send, _) = store
            .queue_upload(
                String::from("send.png"),
                200,
                200.0,
                true,
                Some(AttachmentPreviewUrl::ObjectBlob(String::from("blob:send"))),
            )
            .ok_or("upload send")?;
        drop(store.finish_upload(
            id_send,
            Some("proj-1"),
            Ok(ManagerAttachmentUploadResponse {
                id: String::from("srv-send"),
                name: String::from("send.png"),
                size_bytes: 200,
            }),
        ));

        let (taken, send_fx) = store.take_ready_for_send();
        assert_eq!(taken.len(), 1);
        assert_eq!(taken[0].status.server_id(), Some("srv-send"));
        assert!(send_fx.delete_server_urls.is_empty());
        assert!(store.active_items().is_empty());

        drop(store.switch_bucket(Some(AttachmentBucketKey::Chat(chat_b.clone()))));
        let restore_fx =
            store.restore_after_failed_send_for(&AttachmentBucketKey::Chat(chat_a.clone()), taken);
        assert!(!restore_fx.active_items_changed);
        assert!(store.active_items().is_empty());

        let delete_fx = store.delete_bucket(&chat_a);
        assert_eq!(
            delete_fx.delete_server_urls,
            vec!["/api/projects/proj-1/manager/attachments/srv-send"]
        );
        Ok(())
    }

    #[test]
    fn migrate_new_chat_to_selected_moves_ready_and_in_flight_uploads_cleanly()
    -> Result<(), &'static str> {
        let mut store = StagedAttachmentBucketStore::new_persistent_chat(TEST_ENDPOINT);
        let new_key = chat_key("proj-1", None);
        let created_key = chat_key("proj-1", Some(42));

        drop(store.switch_bucket(Some(AttachmentBucketKey::Chat(new_key.clone()))));
        let (ready_id, _) = store
            .queue_upload(
                String::from("one.png"),
                100,
                100.0,
                true,
                Some(AttachmentPreviewUrl::ObjectBlob(String::from("blob:one"))),
            )
            .ok_or("upload one")?;
        drop(store.finish_upload(
            ready_id,
            Some("proj-1"),
            Ok(ManagerAttachmentUploadResponse {
                id: String::from("srv-one"),
                name: String::from("one.png"),
                size_bytes: 100,
            }),
        ));
        let (inflight_id, _) = store
            .queue_upload(
                String::from("two.png"),
                200,
                200.0,
                true,
                Some(AttachmentPreviewUrl::ObjectBlob(String::from("blob:two"))),
            )
            .ok_or("upload two")?;

        let mig_fx = store.migrate_bucket(&new_key, &created_key, true, true);
        assert!(mig_fx.active_items_changed);
        assert_eq!(store.active_items().len(), 2);

        let done_two = store.finish_upload(
            inflight_id,
            Some("proj-1"),
            Ok(ManagerAttachmentUploadResponse {
                id: String::from("srv-two"),
                name: String::from("two.png"),
                size_bytes: 200,
            }),
        );
        assert!(done_two.attached);
        assert!(done_two.is_active);
        assert_eq!(
            store.active_items()[1].status,
            StagedAttachmentStatus::Ready {
                scope_id: Some(String::from("proj-1")),
                server_id: String::from("srv-two"),
                server_name: String::from("two.png"),
            }
        );
        Ok(())
    }

    #[test]
    fn persistent_single_preserves_ready_server_files_on_unmount() -> Result<(), &'static str> {
        let mut store = StagedAttachmentBucketStore::new_persistent_single(TEST_ENDPOINT);
        let (local_id, _) = store
            .queue_upload(
                String::from("board.png"),
                400,
                400.0,
                true,
                Some(AttachmentPreviewUrl::ObjectBlob(String::from("blob:board"))),
            )
            .ok_or("upload board")?;
        drop(store.finish_upload(
            local_id,
            Some("proj-1"),
            Ok(ManagerAttachmentUploadResponse {
                id: String::from("srv-board"),
                name: String::from("board.png"),
                size_bytes: 400,
            }),
        ));

        let cleanup_fx = store.cleanup_on_unmount();
        assert_eq!(cleanup_fx.revoke_blob_urls, vec!["blob:board"]);
        assert!(cleanup_fx.delete_server_urls.is_empty());
        Ok(())
    }

    #[test]
    fn demoted_server_attachments_target_origin_chat_with_server_preview()
    -> Result<(), &'static str> {
        let mut store = StagedAttachmentBucketStore::new_persistent_chat(TEST_ENDPOINT);
        let chat_a = chat_key("proj-1", Some(1));
        let chat_b = chat_key("proj-1", Some(2));

        drop(store.switch_bucket(Some(AttachmentBucketKey::Chat(chat_b))));
        let prepend_fx = store.prepend_server_attachments_for(
            &AttachmentBucketKey::Chat(chat_a.clone()),
            Some("proj-1"),
            vec![ManagerAttachmentUploadResponse {
                id: String::from("srv-demoted"),
                name: String::from("queued.png"),
                size_bytes: 768,
            }],
        );
        assert!(!prepend_fx.active_items_changed);
        assert!(store.active_items().is_empty());

        drop(store.switch_bucket(Some(AttachmentBucketKey::Chat(chat_a))));
        assert_eq!(store.active_items().len(), 1);
        assert_eq!(
            store.active_items()[0].preview_url,
            Some(AttachmentPreviewUrl::Server(String::from(
                "/api/projects/proj-1/manager/attachments/srv-demoted"
            )))
        );
        Ok(())
    }

    #[test]
    fn park_for_materialization_preserves_in_flight_uploads_and_moves_or_discards_cleanly()
    -> Result<(), &'static str> {
        let mut store = StagedAttachmentBucketStore::new_persistent_chat(TEST_ENDPOINT);
        let new_chat = chat_key("proj-1", None);
        let created_chat = chat_key("proj-1", Some(99));

        drop(store.switch_bucket(Some(AttachmentBucketKey::Chat(new_chat.clone()))));
        let (ready_id, _) = store
            .queue_upload(
                String::from("ready.png"),
                128,
                128.0,
                true,
                Some(AttachmentPreviewUrl::ObjectBlob(String::from("blob:ready"))),
            )
            .ok_or("upload ready")?;
        drop(store.finish_upload(
            ready_id,
            Some("proj-1"),
            Ok(ManagerAttachmentUploadResponse {
                id: String::from("srv-ready"),
                name: String::from("ready.png"),
                size_bytes: 128,
            }),
        ));
        let (inflight_id, _) = store
            .queue_upload(
                String::from("post-blur.png"),
                256,
                256.0,
                true,
                Some(AttachmentPreviewUrl::ObjectBlob(String::from(
                    "blob:post-blur",
                ))),
            )
            .ok_or("upload post-blur")?;

        let (persisted, park_fx) = store.park_bucket_for_materialization(&new_chat, 7);
        assert!(park_fx.active_items_changed);
        assert!(park_fx.abort_local_ids.is_empty());
        assert!(park_fx.revoke_blob_urls.is_empty());
        assert!(park_fx.delete_server_urls.is_empty());
        assert_eq!(persisted.len(), 1);
        assert_eq!(persisted[0].server_id, "srv-ready");
        assert!(store.active_items().is_empty());

        let done_inflight = store.finish_upload(
            inflight_id,
            Some("proj-1"),
            Ok(ManagerAttachmentUploadResponse {
                id: String::from("srv-post-blur"),
                name: String::from("post-blur.png"),
                size_bytes: 256,
            }),
        );
        assert!(done_inflight.attached);
        assert!(!done_inflight.is_active);
        assert!(done_inflight.effects.delete_server_urls.is_empty());

        drop(store.migrate_detached_materialization_bucket(
            Some("proj-1"),
            7,
            &created_chat,
            &persisted,
        ));
        drop(store.switch_bucket(Some(AttachmentBucketKey::Chat(created_chat))));
        assert_eq!(store.active_items().len(), 2);
        assert_eq!(
            store.active_items()[0].status.server_id(),
            Some("srv-ready")
        );
        assert_eq!(
            store.active_items()[1].status.server_id(),
            Some("srv-post-blur")
        );

        drop(store.switch_bucket(Some(AttachmentBucketKey::Chat(new_chat.clone()))));
        let (fail_id, _) = store
            .queue_upload(
                String::from("discarded.png"),
                64,
                64.0,
                true,
                Some(AttachmentPreviewUrl::ObjectBlob(String::from(
                    "blob:discarded",
                ))),
            )
            .ok_or("upload discarded")?;
        drop(store.finish_upload(
            fail_id,
            Some("proj-1"),
            Ok(ManagerAttachmentUploadResponse {
                id: String::from("srv-discarded"),
                name: String::from("discarded.png"),
                size_bytes: 64,
            }),
        ));
        let (discard_persisted, _) = store.park_bucket_for_materialization(&new_chat, 8);
        let discard_fx =
            store.discard_detached_materialization_bucket(Some("proj-1"), 8, &discard_persisted);
        assert_eq!(discard_fx.revoke_blob_urls, vec!["blob:discarded"]);
        assert_eq!(
            discard_fx.delete_server_urls,
            vec!["/api/projects/proj-1/manager/attachments/srv-discarded"]
        );
        Ok(())
    }

    #[test]
    fn hydrated_server_attachments_are_verified_and_missing_items_turn_failed() {
        let mut store = StagedAttachmentBucketStore::new_persistent_chat(TEST_ENDPOINT);
        let chat_a = chat_key("proj-1", Some(5));
        let bucket_a = AttachmentBucketKey::Chat(chat_a);

        drop(store.switch_bucket(Some(bucket_a.clone())));
        drop(store.hydrate_server_attachments(
            &bucket_a,
            Some("proj-1"),
            vec![ManagerAttachmentUploadResponse {
                id: String::from("srv-expired"),
                name: String::from("gone.png"),
                size_bytes: 512,
            }],
        ));
        let checks = store.server_checks_for_bucket(&bucket_a);
        assert_eq!(checks.len(), 1);
        let check = &checks[0];
        assert_eq!(check.server_id, "srv-expired");
        assert_eq!(
            check.url,
            "/api/projects/proj-1/manager/attachments/srv-expired"
        );

        let missing_fx = store
            .mark_server_attachment_missing(
                &check.bucket,
                check.local_id,
                check.scope_id.as_deref(),
                &check.server_id,
            )
            .unwrap_or_default();
        assert!(missing_fx.active_items_changed);
        assert!(matches!(
            &store.active_items()[0].status,
            StagedAttachmentStatus::Failed { message } if message == "File no longer on server"
        ));
        assert!(super::ready_persisted_items(store.active_items()).is_empty());
    }

    fn start_text_upload(store: &mut StagedAttachmentBucketStore) -> Result<u64, &'static str> {
        store
            .queue_upload(String::from("notes.txt"), 1000, 1000.0, false, None)
            .and_then(|_| start_next(store))
            .ok_or("upload should start")
    }

    fn uploading(bytes_sent: f64, health: UploadProgressHealth) -> StagedAttachmentStatus {
        StagedAttachmentStatus::Uploading {
            bytes_sent,
            bytes_total: 1000.0,
            health,
        }
    }

    #[test]
    fn stalled_upload_keeps_its_progress_and_recovers_when_bytes_move_again()
    -> Result<(), &'static str> {
        let mut store = StagedAttachmentBucketStore::new_persistent_single(TEST_ENDPOINT);
        let local_id = start_text_upload(&mut store)?;
        drop(store.update_progress(local_id, 250.0, 1000.0));

        let stalled_fx = store.update_health(local_id, UploadProgressHealth::Stalled);
        assert!(stalled_fx.active_items_changed);
        assert_eq!(
            store.active_items()[0].status,
            uploading(250.0, UploadProgressHealth::Stalled)
        );
        let repeated_fx = store.update_health(local_id, UploadProgressHealth::Stalled);
        assert!(!repeated_fx.active_items_changed);

        let recovered_fx = store.update_health(local_id, UploadProgressHealth::Active);
        assert!(recovered_fx.active_items_changed);
        assert_eq!(
            store.active_items()[0].status,
            uploading(250.0, UploadProgressHealth::Active)
        );
        Ok(())
    }

    #[test]
    fn stalled_and_failed_uploads_restart_from_zero_but_others_do_not() -> Result<(), &'static str>
    {
        let mut store = StagedAttachmentBucketStore::new_persistent_single(TEST_ENDPOINT);
        let local_id = start_text_upload(&mut store)?;
        drop(store.update_progress(local_id, 250.0, 1000.0));
        assert!(store.requeue_upload(local_id, 1000.0).is_none());

        drop(store.update_health(local_id, UploadProgressHealth::Stalled));
        let stalled_retry = store
            .requeue_upload(local_id, 1000.0)
            .ok_or("stalled upload should restart")?;
        assert!(stalled_retry.active_items_changed);
        assert!(stalled_retry.release_source_ids.is_empty());
        assert_eq!(start_next(&mut store), Some(local_id));
        assert_eq!(
            store.active_items()[0].status,
            uploading(0.0, UploadProgressHealth::Active)
        );

        let failure = store.finish_upload(local_id, None, Err(String::from("connection lost")));
        assert!(failure.failed);
        assert!(failure.effects.release_source_ids.is_empty());
        assert!(store.requeue_upload(local_id, 1000.0).is_some());

        let success = store.finish_upload(
            local_id,
            None,
            Ok(ManagerAttachmentUploadResponse {
                id: String::from("srv-notes"),
                name: String::from("notes.txt"),
                size_bytes: 1000,
            }),
        );
        assert!(success.attached);
        assert_eq!(success.effects.release_source_ids, vec![local_id]);
        assert!(store.requeue_upload(local_id, 1000.0).is_none());
        Ok(())
    }

    #[test]
    fn failed_upload_source_is_released_on_remove_bucket_delete_project_switch_and_unmount()
    -> Result<(), &'static str> {
        let chat = chat_key("proj-1", Some(1));
        let discards: [fn(&mut StagedAttachmentBucketStore, &ChatDraftKey, u64) -> Vec<u64>; 4] = [
            |store, _, local_id| store.remove_from_active(local_id).release_source_ids,
            |store, key, _| store.delete_bucket(key).release_source_ids,
            |store, _, _| store.reset_for_project_switch(None).release_source_ids,
            |store, _, _| store.cleanup_on_unmount().release_source_ids,
        ];
        for discard in discards {
            let mut store = StagedAttachmentBucketStore::new_persistent_chat(TEST_ENDPOINT);
            drop(store.switch_bucket(Some(AttachmentBucketKey::Chat(chat.clone()))));
            let local_id = start_text_upload(&mut store)?;
            drop(store.finish_upload(local_id, None, Err(String::from("connection lost"))));
            assert_eq!(discard(&mut store, &chat, local_id), vec![local_id]);
            assert!(store.active_items().is_empty());
        }
        Ok(())
    }

    fn queue_image(store: &mut StagedAttachmentBucketStore, name: &str) -> Option<u64> {
        store
            .queue_upload(
                String::from(name),
                1024,
                1024.0,
                true,
                Some(AttachmentPreviewUrl::ObjectBlob(format!("blob:{name}"))),
            )
            .map(|(local_id, _)| local_id)
    }

    fn store_with_three_queued() -> Option<(StagedAttachmentBucketStore, [u64; 3])> {
        let mut store = StagedAttachmentBucketStore::new_persistent_chat(TEST_ENDPOINT);
        drop(store.switch_bucket(Some(AttachmentBucketKey::Chat(chat_key("proj-1", Some(1))))));
        let ids = [
            queue_image(&mut store, "a.png")?,
            queue_image(&mut store, "b.png")?,
            queue_image(&mut store, "c.png")?,
        ];
        Some((store, ids))
    }

    fn start_next(store: &mut StagedAttachmentBucketStore) -> Option<u64> {
        store.start_next_upload().map(|(local_id, _)| local_id)
    }

    fn uploading_ids(store: &StagedAttachmentBucketStore) -> Vec<u64> {
        store
            .active_items()
            .iter()
            .filter(|item| matches!(item.status, StagedAttachmentStatus::Uploading { .. }))
            .map(|item| item.local_id)
            .collect()
    }

    fn uploaded(name: &str) -> ManagerAttachmentUploadResponse {
        ManagerAttachmentUploadResponse {
            id: format!("srv-{name}"),
            name: String::from(name),
            size_bytes: 1024,
        }
    }

    #[test]
    fn three_attached_files_upload_one_at_a_time_in_order() -> Result<(), &'static str> {
        let (mut store, ids) = store_with_three_queued().ok_or("files should queue")?;
        assert_eq!(store.active_items().len(), 3);
        assert!(uploading_ids(&store).is_empty());
        assert!(
            store
                .active_items()
                .iter()
                .all(|item| item.status.is_uploading() && item.preview_url.is_some())
        );

        for id in ids {
            assert_eq!(start_next(&mut store), Some(id));
            assert_eq!(uploading_ids(&store), vec![id]);
            assert_eq!(start_next(&mut store), None);
            assert!(
                store
                    .finish_upload(id, Some("proj-1"), Ok(uploaded("shot.png")))
                    .attached
            );
        }
        assert_eq!(start_next(&mut store), None);
        assert!(
            store
                .active_items()
                .iter()
                .all(|item| item.status.is_ready())
        );
        Ok(())
    }

    #[test]
    fn removing_the_active_or_a_queued_file_advances_the_queue() -> Result<(), &'static str> {
        let (mut store, [first, second, third]) =
            store_with_three_queued().ok_or("files should queue")?;
        assert_eq!(start_next(&mut store), Some(first));

        let removed_queued = store.remove_from_active(second);
        assert_eq!(removed_queued.abort_local_ids, vec![second]);
        assert_eq!(start_next(&mut store), None);

        let removed_active = store.remove_from_active(first);
        assert_eq!(removed_active.abort_local_ids, vec![first]);
        assert_eq!(start_next(&mut store), Some(third));
        assert_eq!(uploading_ids(&store), vec![third]);
        Ok(())
    }

    #[test]
    fn retried_failed_file_uploads_before_files_that_are_still_waiting() -> Result<(), &'static str>
    {
        let (mut store, [first, second, third]) =
            store_with_three_queued().ok_or("files should queue")?;
        assert_eq!(start_next(&mut store), Some(first));
        assert!(
            store
                .finish_upload(first, Some("proj-1"), Err(String::from("connection lost")))
                .failed
        );
        assert_eq!(start_next(&mut store), Some(second));

        assert!(store.requeue_upload(first, 1024.0).is_some());
        assert!(store.requeue_upload(first, 1024.0).is_none());
        assert_eq!(uploading_ids(&store), vec![second]);
        assert_eq!(start_next(&mut store), None);

        assert!(
            store
                .finish_upload(second, Some("proj-1"), Ok(uploaded("b.png")))
                .attached
        );
        assert_eq!(start_next(&mut store), Some(first));
        assert!(
            store
                .finish_upload(first, Some("proj-1"), Ok(uploaded("a.png")))
                .attached
        );
        assert_eq!(start_next(&mut store), Some(third));
        Ok(())
    }

    #[test]
    fn retried_stalled_upload_restarts_in_its_own_slot() -> Result<(), &'static str> {
        let (mut store, [first, ..]) = store_with_three_queued().ok_or("files should queue")?;
        assert_eq!(start_next(&mut store), Some(first));
        assert!(
            store
                .update_health(first, UploadProgressHealth::Stalled)
                .active_items_changed
        );
        assert!(store.requeue_upload(first, 1024.0).is_some());
        assert_eq!(start_next(&mut store), Some(first));
        assert_eq!(uploading_ids(&store), vec![first]);
        Ok(())
    }

    #[test]
    fn project_switch_releases_the_upload_slot_for_new_files() -> Result<(), &'static str> {
        let (mut store, [first, ..]) = store_with_three_queued().ok_or("files should queue")?;
        assert_eq!(start_next(&mut store), Some(first));
        let next_scope = crate::chat_role::ChatScope::Project(String::from("proj-2"));
        let reset = store.reset_for_project_switch(Some(&next_scope));
        assert_eq!(reset.abort_local_ids.len(), 3);
        assert_eq!(start_next(&mut store), None);

        drop(store.switch_bucket(Some(AttachmentBucketKey::Chat(chat_key("proj-2", Some(9))))));
        let next = queue_image(&mut store, "d.png").ok_or("file should queue")?;
        assert_eq!(start_next(&mut store), Some(next));
        Ok(())
    }
}
