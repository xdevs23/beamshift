// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};

use beamshift_contracts::ManagerAttachmentUploadResponse;

use crate::client_state::{ChatDraftKey, PersistedStagedAttachment};

use super::{
    AttachmentPreviewUrl, MISSING_SERVER_FILE_MESSAGE, PendingStagedAttachment,
    StagedAttachmentEndpoint, StagedAttachmentStatus, build_ready_server_attachment,
    build_restored_staged_attachment, prepend_restored_attachments,
};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AttachmentBucketKey {
    Single,
    Chat(ChatDraftKey),
    DetachedMaterialization { project_id: String, attempt: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ServerAttachmentCheck {
    pub bucket: AttachmentBucketKey,
    pub local_id: u64,
    pub scope_id: String,
    pub server_id: String,
    pub url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BucketMode {
    Single,
    PersistentSingle,
    PersistentChat,
}

#[derive(Debug, Default)]
pub(super) struct BucketMutationEffects {
    pub abort_local_ids: Vec<u64>,
    pub revoke_blob_urls: Vec<String>,
    pub delete_server_urls: Vec<String>,
    pub persist_buckets: Vec<(ChatDraftKey, Vec<PersistedStagedAttachment>)>,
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
    in_flight_bucket: HashMap<u64, AttachmentBucketKey>,
    next_id: u64,
}

impl StagedAttachmentBucketStore {
    #[cfg(test)]
    pub(super) fn new_single(endpoint: StagedAttachmentEndpoint) -> Self {
        Self {
            mode: BucketMode::Single,
            endpoint,
            active_bucket: Some(AttachmentBucketKey::Single),
            buckets: HashMap::new(),
            in_flight_bucket: HashMap::new(),
            next_id: 0,
        }
    }

    pub(super) fn new_persistent_single(endpoint: StagedAttachmentEndpoint) -> Self {
        Self {
            mode: BucketMode::PersistentSingle,
            endpoint,
            active_bucket: Some(AttachmentBucketKey::Single),
            buckets: HashMap::new(),
            in_flight_bucket: HashMap::new(),
            next_id: 0,
        }
    }

    pub(super) fn new_persistent_chat(endpoint: StagedAttachmentEndpoint) -> Self {
        Self {
            mode: BucketMode::PersistentChat,
            endpoint,
            active_bucket: None,
            buckets: HashMap::new(),
            in_flight_bucket: HashMap::new(),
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
        if scope_id.is_empty() || server_id.is_empty() {
            return None;
        }
        Some(ServerAttachmentCheck {
            bucket: bucket.clone(),
            local_id,
            scope_id: scope_id.to_owned(),
            server_id: server_id.to_owned(),
            url: url.clone(),
        })
    }

    pub(super) fn mark_server_attachment_missing(
        &mut self,
        bucket: &AttachmentBucketKey,
        local_id: u64,
        scope_id: &str,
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
        let mut effects = BucketMutationEffects {
            active_items_changed: self.active_bucket.as_ref() == Some(bucket),
            ..BucketMutationEffects::default()
        };
        self.record_bucket_persistence(bucket, &mut effects);
        Some(effects)
    }

    pub(super) fn switch_bucket(
        &mut self,
        next: Option<AttachmentBucketKey>,
        load_persisted: impl FnOnce(&ChatDraftKey) -> Vec<PersistedStagedAttachment>,
    ) -> BucketMutationEffects {
        if self.active_bucket == next {
            return BucketMutationEffects::default();
        }
        let mut effects = BucketMutationEffects {
            active_items_changed: true,
            ..BucketMutationEffects::default()
        };
        self.active_bucket.clone_from(&next);
        if let Some(AttachmentBucketKey::Chat(chat_key)) = next {
            let bucket_key = AttachmentBucketKey::Chat(chat_key.clone());
            if !self.buckets.contains_key(&bucket_key) {
                let restored = self.restore_persisted_list(load_persisted(&chat_key));
                if !restored.is_empty() {
                    if let Some(preview_fn) = self.endpoint.preview {
                        collect_server_checks(
                            preview_fn,
                            &bucket_key,
                            &restored,
                            &mut effects.verify_server_items,
                        );
                    }
                    drop(self.buckets.insert(bucket_key, restored));
                }
            }
        }
        effects
    }

    pub(super) fn begin_upload(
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
                status: StagedAttachmentStatus::Uploading {
                    bytes_sent: 0.0,
                    bytes_total: raw_size,
                },
            });
        drop(self.in_flight_bucket.insert(local_id, bucket));
        Some((
            local_id,
            BucketMutationEffects {
                active_items_changed: true,
                ..BucketMutationEffects::default()
            },
        ))
    }

    pub(super) fn update_progress(
        &mut self,
        local_id: u64,
        loaded: f64,
        total: f64,
    ) -> BucketMutationEffects {
        let Some(bucket) = self.in_flight_bucket.get(&local_id).cloned() else {
            return BucketMutationEffects::default();
        };
        let mut updated = false;
        if let Some(list) = self.buckets.get_mut(&bucket)
            && let Some(item) = list.iter_mut().find(|entry| entry.local_id == local_id)
            && let StagedAttachmentStatus::Uploading {
                bytes_sent,
                bytes_total,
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
        upload_scope_id: &str,
        outcome: Result<ManagerAttachmentUploadResponse, String>,
    ) -> FinishUploadOutcome {
        let mut effects = BucketMutationEffects::default();
        let Some(bucket) = self.in_flight_bucket.remove(&local_id) else {
            if let Ok(resp) = outcome
                && !upload_scope_id.is_empty()
            {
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
                let mut attached = false;
                if let Some(list) = self.buckets.get_mut(&bucket)
                    && let Some(item) = list.iter_mut().find(|entry| entry.local_id == local_id)
                {
                    item.size_bytes = resp.size_bytes;
                    item.status = StagedAttachmentStatus::Ready {
                        scope_id: upload_scope_id.to_owned(),
                        server_id: resp.id.clone(),
                        server_name: resp.name,
                    };
                    attached = true;
                }
                if attached {
                    self.record_bucket_persistence(&bucket, &mut effects);
                    effects.active_items_changed = is_active;
                } else if !upload_scope_id.is_empty() {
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
        if self.in_flight_bucket.remove(&local_id).is_some() {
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
            collect_blob_url(&item, &mut effects.revoke_blob_urls);
            collect_server_delete(self.endpoint.delete, &item, &mut effects.delete_server_urls);
            self.record_bucket_persistence(&bucket, &mut effects);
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
            self.record_bucket_persistence(&bucket, &mut effects);
            effects.active_items_changed = true;
        }
        (taken, effects)
    }

    pub(super) fn restore_after_failed_send_for(
        &mut self,
        target: &AttachmentBucketKey,
        restored: Vec<PendingStagedAttachment>,
        load_persisted: impl FnOnce(&ChatDraftKey) -> Vec<PersistedStagedAttachment>,
    ) -> BucketMutationEffects {
        if restored.is_empty() {
            return BucketMutationEffects::default();
        }
        self.ensure_bucket_loaded(target, load_persisted);
        let list = self.buckets.entry(target.clone()).or_default();
        prepend_restored_attachments(list, restored);
        let mut effects = BucketMutationEffects {
            active_items_changed: self.active_bucket.as_ref() == Some(target),
            ..BucketMutationEffects::default()
        };
        self.record_bucket_persistence(target, &mut effects);
        effects
    }

    pub(super) fn prepend_server_attachments_for(
        &mut self,
        target: &AttachmentBucketKey,
        scope_id: &str,
        attachments: Vec<ManagerAttachmentUploadResponse>,
        load_persisted: impl FnOnce(&ChatDraftKey) -> Vec<PersistedStagedAttachment>,
    ) -> BucketMutationEffects {
        if attachments.is_empty() || scope_id.is_empty() {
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
        self.ensure_bucket_loaded(target, load_persisted);
        let list = self.buckets.entry(target.clone()).or_default();
        prepend_restored_attachments(list, built);
        self.record_bucket_persistence(target, &mut effects);
        effects.active_items_changed = self.active_bucket.as_ref() == Some(target);
        effects
    }

    pub(super) fn migrate_bucket(
        &mut self,
        from: &ChatDraftKey,
        to: &ChatDraftKey,
        clear_from: bool,
        activate_to: bool,
        load_persisted: impl Fn(&ChatDraftKey) -> Vec<PersistedStagedAttachment>,
    ) -> BucketMutationEffects {
        let mut effects = BucketMutationEffects::default();
        let from_key = AttachmentBucketKey::Chat(from.clone());
        let to_key = AttachmentBucketKey::Chat(to.clone());
        if !clear_from {
            if activate_to {
                self.ensure_bucket_loaded(&to_key, |key| load_persisted(key));
                self.active_bucket = Some(to_key);
                effects.active_items_changed = true;
            }
            return effects;
        }

        self.ensure_bucket_loaded(&to_key, |key| load_persisted(key));
        let live_from = self.buckets.remove(&from_key);
        self.reparent_in_flight(&from_key, &to_key);
        effects.persist_buckets.push((from.clone(), Vec::new()));
        let migrated_items = match live_from {
            Some(items) => items,
            None => self.restore_persisted_list(load_persisted(from)),
        };

        if !migrated_items.is_empty() {
            let target_list = self.buckets.entry(to_key.clone()).or_default();
            prepend_restored_attachments(target_list, migrated_items);
        }
        self.record_bucket_persistence(&to_key, &mut effects);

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
        load_persisted: impl FnOnce(&ChatDraftKey) -> Vec<PersistedStagedAttachment>,
    ) -> (Vec<PersistedStagedAttachment>, BucketMutationEffects) {
        let mut effects = BucketMutationEffects::default();
        let from_key = AttachmentBucketKey::Chat(from.clone());
        let detached_key = AttachmentBucketKey::DetachedMaterialization {
            project_id: from.project_id.clone(),
            attempt,
        };
        let live_from = self.buckets.remove(&from_key);
        self.reparent_in_flight(&from_key, &detached_key);
        let parked_items = match live_from {
            Some(items) => items,
            None => self.restore_persisted_list(load_persisted(from)),
        };
        let persisted = ready_persisted_items(&parked_items);
        if !parked_items.is_empty() {
            drop(self.buckets.insert(detached_key, parked_items));
        }
        effects.persist_buckets.push((from.clone(), Vec::new()));
        if self.active_bucket.as_ref() == Some(&from_key) {
            effects.active_items_changed = true;
        }
        (persisted, effects)
    }

    pub(super) fn migrate_detached_materialization_bucket(
        &mut self,
        project_id: &str,
        attempt: u64,
        to: &ChatDraftKey,
        fallback_detached: &[PersistedStagedAttachment],
        load_persisted: impl FnOnce(&ChatDraftKey) -> Vec<PersistedStagedAttachment>,
    ) -> BucketMutationEffects {
        let mut effects = BucketMutationEffects::default();
        let detached_key = AttachmentBucketKey::DetachedMaterialization {
            project_id: project_id.to_owned(),
            attempt,
        };
        let to_key = AttachmentBucketKey::Chat(to.clone());
        self.ensure_bucket_loaded(&to_key, load_persisted);
        let live_detached = self.buckets.remove(&detached_key);
        self.reparent_in_flight(&detached_key, &to_key);
        let migrated_items = match live_detached {
            Some(items) => items,
            None => self.restore_persisted_list(fallback_detached.to_vec()),
        };
        if !migrated_items.is_empty() {
            let target_list = self.buckets.entry(to_key.clone()).or_default();
            prepend_restored_attachments(target_list, migrated_items);
            self.record_bucket_persistence(&to_key, &mut effects);
            if self.active_bucket.as_ref() == Some(&to_key) {
                effects.active_items_changed = true;
            }
        }
        effects
    }

    pub(super) fn discard_detached_materialization_bucket(
        &mut self,
        project_id: &str,
        attempt: u64,
        fallback_detached: &[PersistedStagedAttachment],
    ) -> BucketMutationEffects {
        let detached_key = AttachmentBucketKey::DetachedMaterialization {
            project_id: project_id.to_owned(),
            attempt,
        };
        self.delete_bucket_key(&detached_key, fallback_detached.to_vec())
    }

    pub(super) fn delete_bucket(
        &mut self,
        target: &ChatDraftKey,
        persisted_on_disk: Vec<PersistedStagedAttachment>,
    ) -> BucketMutationEffects {
        let target_key = AttachmentBucketKey::Chat(target.clone());
        let mut effects = self.delete_bucket_key(&target_key, persisted_on_disk);
        effects.persist_buckets.push((target.clone(), Vec::new()));
        effects
    }

    fn delete_bucket_key(
        &mut self,
        target_key: &AttachmentBucketKey,
        persisted_on_disk: Vec<PersistedStagedAttachment>,
    ) -> BucketMutationEffects {
        let mut effects = BucketMutationEffects::default();
        self.abort_in_flight_for(target_key, &mut effects.abort_local_ids);
        let mut deleted_targets = HashSet::new();
        if let Some(removed) = self.buckets.remove(target_key) {
            for item in removed {
                collect_blob_url(&item, &mut effects.revoke_blob_urls);
                if let Some((scope_id, server_id)) = item.status.server_target()
                    && !scope_id.is_empty()
                    && deleted_targets.insert((scope_id.to_owned(), server_id.to_owned()))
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
                    &persisted.scope_id,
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
        scope_id: &str,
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
                    collect_blob_url(&item, &mut effects.revoke_blob_urls);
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
        next_project_id: &str,
    ) -> BucketMutationEffects {
        match self.mode {
            BucketMode::Single | BucketMode::PersistentSingle => {
                self.reset_single_for_project_switch(next_project_id)
            }
            BucketMode::PersistentChat => self.reset_persistent_for_project_switch(next_project_id),
        }
    }

    pub(super) fn cleanup_on_unmount(&mut self) -> BucketMutationEffects {
        let mut effects = BucketMutationEffects::default();
        effects
            .abort_local_ids
            .extend(self.in_flight_bucket.drain().map(|(local_id, _)| local_id));
        let delete_ready_on_server = self.mode == BucketMode::Single;
        let delete_url = self.endpoint.delete;
        for (_, items) in self.buckets.drain() {
            for item in items {
                collect_blob_url(&item, &mut effects.revoke_blob_urls);
                if delete_ready_on_server {
                    collect_server_delete(delete_url, &item, &mut effects.delete_server_urls);
                }
            }
        }
        self.active_bucket = None;
        effects.active_items_changed = true;
        effects
    }

    fn reset_single_for_project_switch(&mut self, next_scope_id: &str) -> BucketMutationEffects {
        let mut effects = BucketMutationEffects::default();
        effects
            .abort_local_ids
            .extend(self.in_flight_bucket.drain().map(|(local_id, _)| local_id));
        let delete_url = self.endpoint.delete;
        if let Some(list) = self.buckets.get_mut(&AttachmentBucketKey::Single) {
            let mut keep = Vec::new();
            for item in list.drain(..) {
                if !next_scope_id.is_empty()
                    && item
                        .status
                        .server_target()
                        .is_some_and(|(scope, _)| scope == next_scope_id)
                {
                    keep.push(item);
                } else {
                    collect_blob_url(&item, &mut effects.revoke_blob_urls);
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
        next_project_id: &str,
    ) -> BucketMutationEffects {
        let mut effects = BucketMutationEffects::default();
        let evicted_keys: Vec<AttachmentBucketKey> = self
            .buckets
            .keys()
            .filter(|key| !bucket_matches_project(key, next_project_id))
            .cloned()
            .collect();
        let in_flight_evicted: Vec<u64> = self
            .in_flight_bucket
            .iter()
            .filter_map(|(&local_id, key)| {
                (!bucket_matches_project(key, next_project_id)).then_some(local_id)
            })
            .collect();
        for local_id in in_flight_evicted {
            drop(self.in_flight_bucket.remove(&local_id));
            effects.abort_local_ids.push(local_id);
        }
        for key in evicted_keys {
            if let Some(items) = self.buckets.remove(&key) {
                for item in items {
                    collect_blob_url(&item, &mut effects.revoke_blob_urls);
                }
            }
        }
        if self
            .active_bucket
            .as_ref()
            .is_some_and(|key| !bucket_matches_project(key, next_project_id))
        {
            self.active_bucket = None;
            effects.active_items_changed = true;
        }
        effects
    }

    fn ensure_bucket_loaded(
        &mut self,
        target: &AttachmentBucketKey,
        load_persisted: impl FnOnce(&ChatDraftKey) -> Vec<PersistedStagedAttachment>,
    ) {
        if let AttachmentBucketKey::Chat(chat_key) = target
            && !self.buckets.contains_key(target)
        {
            let restored = self.restore_persisted_list(load_persisted(chat_key));
            if !restored.is_empty() {
                drop(self.buckets.insert(target.clone(), restored));
            }
        }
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

    fn abort_in_flight_for(&mut self, target: &AttachmentBucketKey, out: &mut Vec<u64>) {
        let matching: Vec<u64> = self
            .in_flight_bucket
            .iter()
            .filter_map(|(&local_id, key)| (key == target).then_some(local_id))
            .collect();
        for local_id in matching {
            drop(self.in_flight_bucket.remove(&local_id));
            out.push(local_id);
        }
    }

    fn reparent_in_flight(&mut self, from: &AttachmentBucketKey, to: &AttachmentBucketKey) {
        for bucket in self.in_flight_bucket.values_mut() {
            if bucket == from {
                bucket.clone_from(to);
            }
        }
    }

    fn record_bucket_persistence(
        &self,
        bucket: &AttachmentBucketKey,
        effects: &mut BucketMutationEffects,
    ) {
        if self.mode == BucketMode::PersistentChat
            && let AttachmentBucketKey::Chat(chat_key) = bucket
        {
            let persisted = self
                .buckets
                .get(bucket)
                .map_or_else(Vec::new, |list| ready_persisted_items(list));
            effects.persist_buckets.push((chat_key.clone(), persisted));
        }
    }
}

fn collect_server_delete(
    delete_url: fn(&str, &str) -> String,
    item: &PendingStagedAttachment,
    out: &mut Vec<String>,
) {
    if let Some((scope_id, server_id)) = item.status.server_target()
        && !scope_id.is_empty()
    {
        out.push(delete_url(scope_id, server_id));
    }
}

fn collect_server_checks(
    preview_fn: fn(&str, &str) -> String,
    bucket: &AttachmentBucketKey,
    items: &[PendingStagedAttachment],
    out: &mut Vec<ServerAttachmentCheck>,
) {
    for item in items {
        if let Some((scope_id, server_id)) = item.status.server_target()
            && !scope_id.is_empty()
            && !server_id.is_empty()
        {
            out.push(ServerAttachmentCheck {
                bucket: bucket.clone(),
                local_id: item.local_id,
                scope_id: scope_id.to_owned(),
                server_id: server_id.to_owned(),
                url: preview_fn(scope_id, server_id),
            });
        }
    }
}

fn bucket_matches_project(key: &AttachmentBucketKey, project_id: &str) -> bool {
    !project_id.is_empty()
        && match key {
            AttachmentBucketKey::Single => false,
            AttachmentBucketKey::Chat(chat) => chat.project_id == project_id,
            AttachmentBucketKey::DetachedMaterialization {
                project_id: bucket_pid,
                ..
            } => bucket_pid == project_id,
        }
}

fn collect_blob_url(item: &PendingStagedAttachment, out: &mut Vec<String>) {
    if let Some(AttachmentPreviewUrl::ObjectBlob(url)) = &item.preview_url {
        out.push(url.clone());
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
    use std::collections::HashMap;

    use beamshift_contracts::ManagerAttachmentUploadResponse;

    use crate::chat_role::ChatSurfaceRole;
    use crate::client_state::{ChatDraftKey, PersistedStagedAttachment};

    use super::{AttachmentBucketKey, StagedAttachmentBucketStore};
    use crate::staged_attachments::{
        AttachmentPreviewUrl, StagedAttachmentEndpoint, StagedAttachmentStatus,
    };

    fn test_upload_url(scope: &str) -> String {
        format!("/api/projects/{scope}/manager/attachments")
    }

    fn test_delete_url(scope: &str, id: &str) -> String {
        format!("/api/projects/{scope}/manager/attachments/{id}")
    }

    fn test_preview_url(scope: &str, id: &str) -> String {
        format!("/api/projects/{scope}/manager/attachments/{id}")
    }

    const TEST_ENDPOINT: StagedAttachmentEndpoint = StagedAttachmentEndpoint {
        upload: test_upload_url,
        delete: test_delete_url,
        preview: Some(test_preview_url),
    };

    fn chat_key(project_id: &str, conversation_id: Option<i64>) -> ChatDraftKey {
        ChatDraftKey::new(ChatSurfaceRole::Manager, project_id, conversation_id)
    }

    #[test]
    fn switching_chats_isolates_attachments_and_restores_chat_a_with_live_blob()
    -> Result<(), &'static str> {
        let mut store = StagedAttachmentBucketStore::new_persistent_chat(TEST_ENDPOINT);
        let mut disk: HashMap<ChatDraftKey, Vec<PersistedStagedAttachment>> = HashMap::new();
        let chat_a = chat_key("proj-1", Some(1));
        let chat_b = chat_key("proj-1", Some(2));

        let sw_a = store.switch_bucket(Some(AttachmentBucketKey::Chat(chat_a.clone())), |_| {
            Vec::new()
        });
        assert!(sw_a.active_items_changed);
        assert!(store.active_items().is_empty());

        let (local_id, begin_fx) = store
            .begin_upload(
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
            "proj-1",
            Ok(ManagerAttachmentUploadResponse {
                id: String::from("srv-1"),
                name: String::from("shot.png"),
                size_bytes: 1024,
            }),
        );
        assert!(done.attached);
        assert!(done.is_active);
        assert!(done.effects.active_items_changed);
        for (key, list) in done.effects.persist_buckets {
            drop(disk.insert(key, list));
        }
        assert_eq!(disk.get(&chat_a).map(Vec::len), Some(1));

        let sw_b = store.switch_bucket(Some(AttachmentBucketKey::Chat(chat_b)), |k| {
            disk.get(k).cloned().unwrap_or_default()
        });
        assert!(sw_b.active_items_changed);
        assert!(sw_b.delete_server_urls.is_empty());
        assert!(sw_b.revoke_blob_urls.is_empty());
        assert!(store.active_items().is_empty());

        let sw_back = store.switch_bucket(Some(AttachmentBucketKey::Chat(chat_a)), |k| {
            disk.get(k).cloned().unwrap_or_default()
        });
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

        drop(
            store.switch_bucket(Some(AttachmentBucketKey::Chat(chat_a.clone())), |_| {
                Vec::new()
            }),
        );
        let (local_id, _) = store
            .begin_upload(
                String::from("delayed.png"),
                2048,
                2048.0,
                true,
                Some(AttachmentPreviewUrl::ObjectBlob(String::from("blob:a"))),
            )
            .ok_or("upload should begin")?;

        drop(store.switch_bucket(Some(AttachmentBucketKey::Chat(chat_b)), |_| Vec::new()));
        assert!(store.active_items().is_empty());

        let progress = store.update_progress(local_id, 1024.0, 2048.0);
        assert!(!progress.active_items_changed);
        assert!(store.active_items().is_empty());

        let done = store.finish_upload(
            local_id,
            "proj-1",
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
        assert_eq!(done.effects.persist_buckets.len(), 1);
        assert_eq!(done.effects.persist_buckets[0].0, chat_a);
        assert_eq!(
            done.effects.persist_buckets[0].1[0].server_id,
            "srv-delayed"
        );

        drop(store.switch_bucket(Some(AttachmentBucketKey::Chat(chat_a)), |_| Vec::new()));
        assert_eq!(store.active_items().len(), 1);
        assert!(store.active_items()[0].status.is_ready());
        assert_eq!(
            store.active_items()[0].status.server_id(),
            Some("srv-delayed")
        );
        Ok(())
    }

    #[test]
    fn unmount_and_project_switch_preserve_ready_server_files_and_restore_server_preview_url()
    -> Result<(), &'static str> {
        let mut store = StagedAttachmentBucketStore::new_persistent_chat(TEST_ENDPOINT);
        let mut disk: HashMap<ChatDraftKey, Vec<PersistedStagedAttachment>> = HashMap::new();
        let chat_a = chat_key("proj-1", Some(1));

        drop(
            store.switch_bucket(Some(AttachmentBucketKey::Chat(chat_a.clone())), |_| {
                Vec::new()
            }),
        );
        let (ready_id, _) = store
            .begin_upload(
                String::from("ready.png"),
                512,
                512.0,
                true,
                Some(AttachmentPreviewUrl::ObjectBlob(String::from("blob:ready"))),
            )
            .ok_or("upload should begin")?;
        let done = store.finish_upload(
            ready_id,
            "proj-1",
            Ok(ManagerAttachmentUploadResponse {
                id: String::from("srv-ready"),
                name: String::from("ready.png"),
                size_bytes: 512,
            }),
        );
        for (k, v) in done.effects.persist_buckets {
            drop(disk.insert(k, v));
        }
        let (inflight_id, _) = store
            .begin_upload(
                String::from("pending.png"),
                999,
                999.0,
                true,
                Some(AttachmentPreviewUrl::ObjectBlob(String::from(
                    "blob:pending",
                ))),
            )
            .ok_or("second upload should begin")?;

        let reset_fx = store.reset_for_project_switch("proj-2");
        assert_eq!(reset_fx.abort_local_ids, vec![inflight_id]);
        assert_eq!(reset_fx.revoke_blob_urls.len(), 2);
        assert!(reset_fx.delete_server_urls.is_empty());
        assert!(reset_fx.persist_buckets.is_empty());
        assert!(store.active_items().is_empty());

        let remount_sw = store.switch_bucket(Some(AttachmentBucketKey::Chat(chat_a)), |k| {
            disk.get(k).cloned().unwrap_or_default()
        });
        assert!(remount_sw.active_items_changed);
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
        assert!(unmount_fx.persist_buckets.is_empty());
        Ok(())
    }

    #[test]
    fn explicit_remove_delete_bucket_and_send_clear_server_and_persisted_storage()
    -> Result<(), &'static str> {
        let mut store = StagedAttachmentBucketStore::new_persistent_chat(TEST_ENDPOINT);
        let chat_a = chat_key("proj-1", Some(1));
        let chat_b = chat_key("proj-1", Some(2));

        drop(
            store.switch_bucket(Some(AttachmentBucketKey::Chat(chat_a.clone())), |_| {
                Vec::new()
            }),
        );
        let (id_a, _) = store
            .begin_upload(
                String::from("a.png"),
                100,
                100.0,
                true,
                Some(AttachmentPreviewUrl::ObjectBlob(String::from("blob:a"))),
            )
            .ok_or("upload a")?;
        drop(store.finish_upload(
            id_a,
            "proj-1",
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
        assert_eq!(
            remove_fx.persist_buckets,
            vec![(chat_a.clone(), Vec::new())]
        );
        assert!(store.active_items().is_empty());

        let (id_send, _) = store
            .begin_upload(
                String::from("send.png"),
                200,
                200.0,
                true,
                Some(AttachmentPreviewUrl::ObjectBlob(String::from("blob:send"))),
            )
            .ok_or("upload send")?;
        drop(store.finish_upload(
            id_send,
            "proj-1",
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
        assert_eq!(send_fx.persist_buckets, vec![(chat_a.clone(), Vec::new())]);
        assert!(store.active_items().is_empty());

        drop(
            store.switch_bucket(Some(AttachmentBucketKey::Chat(chat_b.clone())), |_| {
                Vec::new()
            }),
        );
        let restore_fx = store.restore_after_failed_send_for(
            &AttachmentBucketKey::Chat(chat_a.clone()),
            taken,
            |_| Vec::new(),
        );
        assert!(!restore_fx.active_items_changed);
        assert!(store.active_items().is_empty());
        assert_eq!(restore_fx.persist_buckets.len(), 1);
        assert_eq!(restore_fx.persist_buckets[0].0, chat_a);
        assert_eq!(restore_fx.persist_buckets[0].1[0].server_id, "srv-send");

        let persisted_b = vec![PersistedStagedAttachment {
            scope_id: String::from("proj-1"),
            server_id: String::from("srv-disk-b"),
            file_name: String::from("b.png"),
            server_name: String::from("b.png"),
            size_bytes: 300,
            is_image: true,
        }];
        let delete_fx = store.delete_bucket(&chat_b, persisted_b);
        assert_eq!(
            delete_fx.delete_server_urls,
            vec!["/api/projects/proj-1/manager/attachments/srv-disk-b"]
        );
        assert_eq!(delete_fx.persist_buckets, vec![(chat_b, Vec::new())]);
        Ok(())
    }

    #[test]
    fn migrate_new_chat_to_selected_moves_ready_and_in_flight_uploads_cleanly()
    -> Result<(), &'static str> {
        let mut store = StagedAttachmentBucketStore::new_persistent_chat(TEST_ENDPOINT);
        let new_key = chat_key("proj-1", None);
        let created_key = chat_key("proj-1", Some(42));

        drop(
            store.switch_bucket(Some(AttachmentBucketKey::Chat(new_key.clone())), |_| {
                Vec::new()
            }),
        );
        let (ready_id, _) = store
            .begin_upload(
                String::from("one.png"),
                100,
                100.0,
                true,
                Some(AttachmentPreviewUrl::ObjectBlob(String::from("blob:one"))),
            )
            .ok_or("upload one")?;
        drop(store.finish_upload(
            ready_id,
            "proj-1",
            Ok(ManagerAttachmentUploadResponse {
                id: String::from("srv-one"),
                name: String::from("one.png"),
                size_bytes: 100,
            }),
        ));
        let (inflight_id, _) = store
            .begin_upload(
                String::from("two.png"),
                200,
                200.0,
                true,
                Some(AttachmentPreviewUrl::ObjectBlob(String::from("blob:two"))),
            )
            .ok_or("upload two")?;

        let mig_fx = store.migrate_bucket(&new_key, &created_key, true, true, |_| Vec::new());
        assert!(mig_fx.active_items_changed);
        assert_eq!(store.active_items().len(), 2);
        assert!(
            mig_fx
                .persist_buckets
                .iter()
                .any(|(k, v)| k == &new_key && v.is_empty())
        );
        assert!(
            mig_fx
                .persist_buckets
                .iter()
                .any(|(k, v)| k == &created_key && v.len() == 1 && v[0].server_id == "srv-one")
        );

        let done_two = store.finish_upload(
            inflight_id,
            "proj-1",
            Ok(ManagerAttachmentUploadResponse {
                id: String::from("srv-two"),
                name: String::from("two.png"),
                size_bytes: 200,
            }),
        );
        assert!(done_two.attached);
        assert!(done_two.is_active);
        assert_eq!(done_two.effects.persist_buckets.len(), 1);
        assert_eq!(done_two.effects.persist_buckets[0].0, created_key);
        assert_eq!(done_two.effects.persist_buckets[0].1.len(), 2);
        assert_eq!(
            store.active_items()[1].status,
            StagedAttachmentStatus::Ready {
                scope_id: String::from("proj-1"),
                server_id: String::from("srv-two"),
                server_name: String::from("two.png"),
            }
        );
        Ok(())
    }

    #[test]
    fn single_mode_deletes_unclaimed_ready_attachments_on_unmount() -> Result<(), &'static str> {
        let mut store = StagedAttachmentBucketStore::new_single(TEST_ENDPOINT);
        let (local_id, _) = store
            .begin_upload(
                String::from("board.png"),
                400,
                400.0,
                true,
                Some(AttachmentPreviewUrl::ObjectBlob(String::from("blob:board"))),
            )
            .ok_or("upload board")?;
        drop(store.finish_upload(
            local_id,
            "proj-1",
            Ok(ManagerAttachmentUploadResponse {
                id: String::from("srv-board"),
                name: String::from("board.png"),
                size_bytes: 400,
            }),
        ));

        let cleanup_fx = store.cleanup_on_unmount();
        assert_eq!(cleanup_fx.revoke_blob_urls, vec!["blob:board"]);
        assert_eq!(
            cleanup_fx.delete_server_urls,
            vec!["/api/projects/proj-1/manager/attachments/srv-board"]
        );
        Ok(())
    }

    #[test]
    fn demoted_server_attachments_target_origin_chat_with_server_preview()
    -> Result<(), &'static str> {
        let mut store = StagedAttachmentBucketStore::new_persistent_chat(TEST_ENDPOINT);
        let chat_a = chat_key("proj-1", Some(1));
        let chat_b = chat_key("proj-1", Some(2));

        drop(store.switch_bucket(Some(AttachmentBucketKey::Chat(chat_b)), |_| Vec::new()));
        let prepend_fx = store.prepend_server_attachments_for(
            &AttachmentBucketKey::Chat(chat_a.clone()),
            "proj-1",
            vec![ManagerAttachmentUploadResponse {
                id: String::from("srv-demoted"),
                name: String::from("queued.png"),
                size_bytes: 768,
            }],
            |_| Vec::new(),
        );
        assert!(!prepend_fx.active_items_changed);
        assert!(store.active_items().is_empty());
        assert_eq!(prepend_fx.persist_buckets.len(), 1);
        assert_eq!(prepend_fx.persist_buckets[0].0, chat_a);
        assert_eq!(prepend_fx.persist_buckets[0].1[0].server_id, "srv-demoted");

        drop(store.switch_bucket(Some(AttachmentBucketKey::Chat(chat_a)), |_| Vec::new()));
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

        drop(
            store.switch_bucket(Some(AttachmentBucketKey::Chat(new_chat.clone())), |_| {
                Vec::new()
            }),
        );
        let (ready_id, _) = store
            .begin_upload(
                String::from("ready.png"),
                128,
                128.0,
                true,
                Some(AttachmentPreviewUrl::ObjectBlob(String::from("blob:ready"))),
            )
            .ok_or("upload ready")?;
        drop(store.finish_upload(
            ready_id,
            "proj-1",
            Ok(ManagerAttachmentUploadResponse {
                id: String::from("srv-ready"),
                name: String::from("ready.png"),
                size_bytes: 128,
            }),
        ));
        let (inflight_id, _) = store
            .begin_upload(
                String::from("post-blur.png"),
                256,
                256.0,
                true,
                Some(AttachmentPreviewUrl::ObjectBlob(String::from(
                    "blob:post-blur",
                ))),
            )
            .ok_or("upload post-blur")?;

        let (persisted, park_fx) =
            store.park_bucket_for_materialization(&new_chat, 7, |_| Vec::new());
        assert!(park_fx.active_items_changed);
        assert!(park_fx.abort_local_ids.is_empty());
        assert!(park_fx.revoke_blob_urls.is_empty());
        assert!(park_fx.delete_server_urls.is_empty());
        assert_eq!(
            park_fx.persist_buckets,
            vec![(new_chat.clone(), Vec::new())]
        );
        assert_eq!(persisted.len(), 1);
        assert_eq!(persisted[0].server_id, "srv-ready");
        assert!(store.active_items().is_empty());

        let done_inflight = store.finish_upload(
            inflight_id,
            "proj-1",
            Ok(ManagerAttachmentUploadResponse {
                id: String::from("srv-post-blur"),
                name: String::from("post-blur.png"),
                size_bytes: 256,
            }),
        );
        assert!(done_inflight.attached);
        assert!(!done_inflight.is_active);
        assert!(done_inflight.effects.delete_server_urls.is_empty());

        let migrate_fx = store.migrate_detached_materialization_bucket(
            "proj-1",
            7,
            &created_chat,
            &persisted,
            |_| Vec::new(),
        );
        assert_eq!(migrate_fx.persist_buckets.len(), 1);
        assert_eq!(migrate_fx.persist_buckets[0].0, created_chat);
        assert_eq!(migrate_fx.persist_buckets[0].1.len(), 2);
        assert_eq!(migrate_fx.persist_buckets[0].1[0].server_id, "srv-ready");
        assert_eq!(
            migrate_fx.persist_buckets[0].1[1].server_id,
            "srv-post-blur"
        );
        assert!(store.active_items().is_empty());

        let (fail_id, _) = store
            .begin_upload(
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
            "proj-1",
            Ok(ManagerAttachmentUploadResponse {
                id: String::from("srv-discarded"),
                name: String::from("discarded.png"),
                size_bytes: 64,
            }),
        ));
        let (discard_persisted, _) =
            store.park_bucket_for_materialization(&new_chat, 8, |_| Vec::new());
        let discard_fx =
            store.discard_detached_materialization_bucket("proj-1", 8, &discard_persisted);
        assert_eq!(discard_fx.revoke_blob_urls, vec!["blob:discarded"]);
        assert_eq!(
            discard_fx.delete_server_urls,
            vec!["/api/projects/proj-1/manager/attachments/srv-discarded"]
        );
        Ok(())
    }

    #[test]
    fn migrate_bucket_never_resurrects_removed_items_or_duplicates_when_clear_from_is_false()
    -> Result<(), &'static str> {
        let mut store = StagedAttachmentBucketStore::new_persistent_chat(TEST_ENDPOINT);
        let mut disk: HashMap<ChatDraftKey, Vec<PersistedStagedAttachment>> = HashMap::new();
        let new_key = chat_key("proj-1", None);
        let created_key = chat_key("proj-1", Some(12));
        let other_key = chat_key("proj-1", Some(13));

        drop(
            store.switch_bucket(Some(AttachmentBucketKey::Chat(new_key.clone())), |_| {
                Vec::new()
            }),
        );
        let (id, _) = store
            .begin_upload(
                String::from("shot.png"),
                128,
                128.0,
                true,
                Some(AttachmentPreviewUrl::ObjectBlob(String::from("blob:shot"))),
            )
            .ok_or("upload shot")?;
        let done = store.finish_upload(
            id,
            "proj-1",
            Ok(ManagerAttachmentUploadResponse {
                id: String::from("srv-shot"),
                name: String::from("shot.png"),
                size_bytes: 128,
            }),
        );
        for (k, v) in done.effects.persist_buckets {
            drop(disk.insert(k, v));
        }

        let no_dup_fx = store.migrate_bucket(&new_key, &created_key, false, false, |k| {
            disk.get(k).cloned().unwrap_or_default()
        });
        assert!(no_dup_fx.persist_buckets.is_empty());
        assert!(!store.has_any_for_bucket(&AttachmentBucketKey::Chat(created_key.clone())));
        assert!(store.has_any_for_bucket(&AttachmentBucketKey::Chat(new_key.clone())));

        let remove_fx = store.remove_from_active(id);
        for (k, v) in remove_fx.persist_buckets {
            drop(disk.insert(k, v));
        }
        let mig_fx = store.migrate_bucket(&new_key, &other_key, true, true, |k| {
            disk.get(k).cloned().unwrap_or_default()
        });
        assert!(mig_fx.active_items_changed);
        assert!(store.active_items().is_empty());
        assert!(
            mig_fx
                .persist_buckets
                .iter()
                .all(|(_, list)| list.is_empty())
        );
        Ok(())
    }

    #[test]
    fn hydrated_server_attachments_are_verified_and_missing_items_turn_failed_and_drop_from_storage()
     {
        let mut store = StagedAttachmentBucketStore::new_persistent_chat(TEST_ENDPOINT);
        let chat_a = chat_key("proj-1", Some(5));
        let persisted = vec![PersistedStagedAttachment {
            scope_id: String::from("proj-1"),
            server_id: String::from("srv-expired"),
            file_name: String::from("gone.png"),
            server_name: String::from("gone.png"),
            size_bytes: 512,
            is_image: true,
        }];

        let sw_fx = store.switch_bucket(Some(AttachmentBucketKey::Chat(chat_a.clone())), |_| {
            persisted.clone()
        });
        assert_eq!(sw_fx.verify_server_items.len(), 1);
        let check = &sw_fx.verify_server_items[0];
        assert_eq!(check.server_id, "srv-expired");
        assert_eq!(
            check.url,
            "/api/projects/proj-1/manager/attachments/srv-expired"
        );

        let missing_fx = store
            .mark_server_attachment_missing(
                &check.bucket,
                check.local_id,
                &check.scope_id,
                &check.server_id,
            )
            .unwrap_or_default();
        assert!(missing_fx.active_items_changed);
        assert_eq!(missing_fx.persist_buckets, vec![(chat_a, Vec::new())]);
        assert!(matches!(
            &store.active_items()[0].status,
            StagedAttachmentStatus::Failed { message } if message == "File no longer on server"
        ));
        assert!(super::ready_persisted_items(store.active_items()).is_empty());
    }
}
