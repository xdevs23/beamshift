// SPDX-License-Identifier: AGPL-3.0-only

mod buckets;

use std::collections::{HashMap, HashSet};

use beamshift_contracts::{ManagerAttachmentUploadResponse, is_safe_inline_image};
use leptos::html::Input;
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::{ClipboardEvent, DataTransfer, DragEvent, File, Url};

use crate::api::{self, ClientApiError};
use crate::attachment_drop::{DragDropState, DroppedItems};
use crate::attachments::{StreamingFileUpload, whole_percent};
use crate::attachments_ui::file_list_items;
use crate::client_state::{
    ChatDraftKey, PersistedStagedAttachment, load_chat_draft_extras, update_chat_draft_extras,
};
use crate::float_convert::float_to_u64;

use self::buckets::{
    AttachmentBucketKey, BucketMutationEffects, ServerAttachmentCheck, StagedAttachmentBucketStore,
    ready_persisted_items,
};

const KB: u64 = 1024;
const MB: u64 = KB * 1024;
const GB: u64 = MB * 1024;
pub(crate) const MISSING_SERVER_FILE_MESSAGE: &str = "File no longer on server";
const WAIT_FOR_CHAT_MESSAGE: &str = "Wait for the chat to load before attaching files";

#[derive(Debug, Clone, Copy)]
pub struct StagedAttachmentEndpoint {
    pub upload: fn(&str) -> String,
    pub delete: fn(&str, &str) -> String,
    pub preview: Option<fn(&str, &str) -> String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachmentPreviewUrl {
    ObjectBlob(String),
    Server(String),
}

impl AttachmentPreviewUrl {
    #[must_use]
    pub fn into_string(self) -> String {
        match self {
            Self::ObjectBlob(url) | Self::Server(url) => url,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum StagedAttachmentStatus {
    Uploading {
        bytes_sent: f64,
        bytes_total: f64,
    },
    Ready {
        scope_id: String,
        server_id: String,
        server_name: String,
    },
    Failed {
        message: String,
    },
}

impl StagedAttachmentStatus {
    #[must_use]
    pub const fn is_uploading(&self) -> bool {
        matches!(self, Self::Uploading { .. })
    }

    #[must_use]
    pub const fn is_ready(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }

    #[must_use]
    pub const fn is_failed(&self) -> bool {
        matches!(self, Self::Failed { .. })
    }

    #[must_use]
    pub fn uploaded_percent(&self) -> u8 {
        match self {
            Self::Uploading {
                bytes_sent,
                bytes_total,
            } => whole_percent(*bytes_sent, *bytes_total),
            Self::Ready { .. } => 100,
            Self::Failed { .. } => 0,
        }
    }

    #[must_use]
    pub fn server_id(&self) -> Option<&str> {
        match self {
            Self::Ready { server_id, .. } => Some(server_id.as_str()),
            Self::Uploading { .. } | Self::Failed { .. } => None,
        }
    }

    #[must_use]
    pub fn server_target(&self) -> Option<(&str, &str)> {
        match self {
            Self::Ready {
                scope_id,
                server_id,
                ..
            } => Some((scope_id.as_str(), server_id.as_str())),
            Self::Uploading { .. } | Self::Failed { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PendingStagedAttachment {
    pub local_id: u64,
    pub file_name: String,
    pub size_bytes: u64,
    pub is_image: bool,
    pub preview_url: Option<AttachmentPreviewUrl>,
    pub status: StagedAttachmentStatus,
}

impl PendingStagedAttachment {
    #[must_use]
    pub fn to_persisted(&self) -> Option<PersistedStagedAttachment> {
        match &self.status {
            StagedAttachmentStatus::Ready {
                scope_id,
                server_id,
                server_name,
            } if !scope_id.is_empty() && !server_id.is_empty() => Some(PersistedStagedAttachment {
                scope_id: scope_id.clone(),
                server_id: server_id.clone(),
                file_name: self.file_name.clone(),
                server_name: server_name.clone(),
                size_bytes: self.size_bytes,
                is_image: self.is_image,
            }),
            StagedAttachmentStatus::Ready { .. }
            | StagedAttachmentStatus::Uploading { .. }
            | StagedAttachmentStatus::Failed { .. } => None,
        }
    }
}

pub struct StagedSendAttachments {
    items: Vec<PendingStagedAttachment>,
    delete_url: fn(&str, &str) -> String,
}

impl StagedSendAttachments {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    #[must_use]
    pub fn attachment_ids(&self) -> Vec<String> {
        self.items
            .iter()
            .filter_map(|item| item.status.server_id().map(str::to_owned))
            .collect()
    }

    #[must_use]
    pub fn persisted_items(&self) -> Vec<PersistedStagedAttachment> {
        ready_persisted_items(&self.items)
    }

    #[must_use]
    pub fn into_items(mut self) -> Vec<PendingStagedAttachment> {
        std::mem::take(&mut self.items)
    }

    pub fn discard_on_server(self) {
        let delete_url = self.delete_url;
        for item in &self.items {
            if let Some((scope_id, server_id)) = item.status.server_target()
                && !scope_id.is_empty()
            {
                delete_server_attachment_bg(delete_url(scope_id, server_id));
            }
        }
    }
}

impl Drop for StagedSendAttachments {
    fn drop(&mut self) {
        for item in self.items.drain(..) {
            revoke_item_preview(&item);
        }
    }
}

#[derive(Clone, Copy)]
pub struct StagedAttachmentController {
    pub items: RwSignal<Vec<PendingStagedAttachment>>,
    pub last_announcement: RwSignal<String>,
    scope_id: Memo<String>,
    endpoint: StagedAttachmentEndpoint,
    store: StoredValue<StagedAttachmentBucketStore, LocalStorage>,
    in_flight: StoredValue<HashMap<u64, StreamingFileUpload>, LocalStorage>,
    show_toast: Callback<(String, bool)>,
}

impl StagedAttachmentController {
    pub fn new(
        scope_id: Memo<String>,
        endpoint: StagedAttachmentEndpoint,
        show_toast: Callback<(String, bool)>,
    ) -> Self {
        Self::create(
            scope_id,
            endpoint,
            StagedAttachmentBucketStore::new_single(endpoint),
            show_toast,
        )
    }

    pub fn new_persistent_chat(
        scope_id: Memo<String>,
        endpoint: StagedAttachmentEndpoint,
        show_toast: Callback<(String, bool)>,
    ) -> Self {
        Self::create(
            scope_id,
            endpoint,
            StagedAttachmentBucketStore::new_persistent_chat(endpoint),
            show_toast,
        )
    }

    fn create(
        scope_id: Memo<String>,
        endpoint: StagedAttachmentEndpoint,
        bucket_store: StagedAttachmentBucketStore,
        show_toast: Callback<(String, bool)>,
    ) -> Self {
        let items = RwSignal::new(Vec::<PendingStagedAttachment>::new());
        let last_announcement = RwSignal::new(String::new());
        let controller = Self {
            items,
            last_announcement,
            scope_id,
            endpoint,
            store: StoredValue::new_local(bucket_store),
            in_flight: StoredValue::new_local(HashMap::new()),
            show_toast,
        };
        on_cleanup(move || controller.cleanup_on_unmount());
        controller
    }

    #[must_use]
    pub fn has_any(self) -> bool {
        self.items.with(|list| !list.is_empty())
    }

    #[must_use]
    pub fn has_ready(self) -> bool {
        self.items
            .with(|list| list.iter().any(|item| item.status.is_ready()))
    }

    #[must_use]
    pub fn has_uploading(self) -> bool {
        self.items
            .with(|list| list.iter().any(|item| item.status.is_uploading()))
    }

    #[must_use]
    pub fn has_failed(self) -> bool {
        self.items
            .with(|list| list.iter().any(|item| item.status.is_failed()))
    }

    #[must_use]
    pub fn has_ready_untracked(self) -> bool {
        self.items
            .try_with_untracked(|list| list.iter().any(|item| item.status.is_ready()))
            .unwrap_or(false)
    }

    #[must_use]
    pub fn has_uploading_untracked(self) -> bool {
        self.items
            .try_with_untracked(|list| list.iter().any(|item| item.status.is_uploading()))
            .unwrap_or(false)
    }

    #[must_use]
    pub fn has_failed_untracked(self) -> bool {
        self.items
            .try_with_untracked(|list| list.iter().any(|item| item.status.is_failed()))
            .unwrap_or(false)
    }

    #[must_use]
    pub fn has_any_for_chat_key(self, key: &ChatDraftKey) -> bool {
        let in_memory = self
            .store
            .try_with_value(|store| {
                store.has_any_for_bucket(&AttachmentBucketKey::Chat(key.clone()))
            })
            .unwrap_or(false);
        in_memory || !load_persisted_for_chat_key(key).is_empty()
    }

    pub fn verify_bucket_attachments(self, key: &ChatDraftKey) {
        let in_current_project = !self.store.is_disposed()
            && self.scope_id.try_get_untracked().as_deref() == Some(key.project_id.as_str());
        if in_current_project {
            if let Some(checks) = self.store.try_with_value(|store| {
                store.server_checks_for_bucket(&AttachmentBucketKey::Chat(key.clone()))
            }) {
                self.spawn_server_checks(checks);
            }
            return;
        }
        let Some(preview_fn) = self.endpoint.preview else {
            return;
        };
        let persisted = load_persisted_for_chat_key(key);
        verify_persisted_in_storage(key, persisted, preview_fn);
    }

    pub fn verify_active_attachment_preview(self, local_id: u64) {
        if let Some(Some(check)) = self
            .store
            .try_with_value(|store| store.server_check_for_active_preview(local_id))
        {
            self.spawn_server_checks(vec![check]);
        }
    }

    pub fn switch_chat_bucket(self, key: Option<ChatDraftKey>) {
        if self.store.is_disposed() {
            return;
        }
        let target = key.map(AttachmentBucketKey::Chat);
        if let Some(effects) = self
            .store
            .try_update_value(|store| store.switch_bucket(target, load_persisted_for_chat_key))
        {
            self.apply_effects(effects);
        }
    }

    pub fn attach_files(self, files: Vec<File>) {
        if files.is_empty() {
            return;
        }
        let Some(scope) = self
            .scope_id
            .try_get_untracked()
            .filter(|scope| !scope.is_empty())
        else {
            return;
        };
        if !self.has_active_bucket() {
            self.notify_wait_for_chat();
            return;
        }
        let url = (self.endpoint.upload)(&scope);
        for file in files {
            self.start_file_upload(&scope, &url, &file);
        }
    }

    fn has_active_bucket(self) -> bool {
        self.store
            .try_with_value(StagedAttachmentBucketStore::has_active_bucket)
            .unwrap_or(false)
    }

    fn notify_wait_for_chat(self) {
        if !self.items.is_disposed() {
            self.show_toast
                .run((String::from(WAIT_FOR_CHAT_MESSAGE), true));
        }
    }

    pub fn remove(self, local_id: u64) {
        if let Some(effects) = self
            .store
            .try_update_value(|store| store.remove_from_active(local_id))
        {
            self.apply_effects(effects);
        }
    }

    pub fn report_folders_skipped(self) {
        self.show_toast
            .run((String::from("Folders can't be uploaded"), true));
    }

    #[must_use]
    pub fn take_ready_for_send(self) -> StagedSendAttachments {
        let taken = self
            .store
            .try_update_value(StagedAttachmentBucketStore::take_ready_for_send)
            .map_or_else(Vec::new, |(items, effects)| {
                self.apply_effects(effects);
                items
            });
        StagedSendAttachments {
            items: taken,
            delete_url: self.endpoint.delete,
        }
    }

    pub fn restore_after_failed_send(self, staged: StagedSendAttachments) {
        if staged.is_empty() {
            return;
        }
        if self.items.is_disposed() {
            staged.discard_on_server();
            return;
        }
        let restored = staged.into_items();
        if let Some(effects) = self.store.try_update_value(|store| {
            store.restore_after_failed_send_for(
                &AttachmentBucketKey::Single,
                restored,
                load_persisted_for_chat_key,
            )
        }) {
            self.apply_effects(effects);
        }
    }

    pub fn restore_after_failed_send_for(self, key: &ChatDraftKey, staged: StagedSendAttachments) {
        if staged.is_empty() {
            return;
        }
        let in_current_project = !self.items.is_disposed()
            && self.scope_id.try_get_untracked().as_deref() == Some(key.project_id.as_str());
        if in_current_project {
            let restored = staged.into_items();
            if let Some(effects) = self.store.try_update_value(|store| {
                store.restore_after_failed_send_for(
                    &AttachmentBucketKey::Chat(key.clone()),
                    restored,
                    load_persisted_for_chat_key,
                )
            }) {
                self.apply_effects(effects);
            }
            return;
        }
        let persisted = staged.persisted_items();
        prepend_persisted_attachments_in_storage(key, &persisted);
        drop(staged);
    }

    pub fn prepend_server_attachments_for(
        self,
        key: &ChatDraftKey,
        scope_id: &str,
        attachments: Vec<ManagerAttachmentUploadResponse>,
    ) {
        if attachments.is_empty() || scope_id.is_empty() {
            return;
        }
        let in_current_project = !self.items.is_disposed()
            && self.scope_id.try_get_untracked().as_deref() == Some(key.project_id.as_str());
        if in_current_project {
            if let Some(effects) = self.store.try_update_value(|store| {
                store.prepend_server_attachments_for(
                    &AttachmentBucketKey::Chat(key.clone()),
                    scope_id,
                    attachments,
                    load_persisted_for_chat_key,
                )
            }) {
                self.apply_effects(effects);
            }
            return;
        }
        let persisted: Vec<PersistedStagedAttachment> = attachments
            .into_iter()
            .map(|att| server_response_to_persisted(scope_id, att))
            .collect();
        prepend_persisted_attachments_in_storage(key, &persisted);
    }

    pub fn migrate_chat_bucket(
        self,
        from: &ChatDraftKey,
        to: &ChatDraftKey,
        clear_from: bool,
        activate_to: bool,
    ) {
        let same_live_project = !self.items.is_disposed()
            && from.project_id == to.project_id
            && self.scope_id.try_get_untracked().as_deref() == Some(from.project_id.as_str());
        if same_live_project {
            if let Some(effects) = self.store.try_update_value(|store| {
                store.migrate_bucket(
                    from,
                    to,
                    clear_from,
                    activate_to,
                    load_persisted_for_chat_key,
                )
            }) {
                self.apply_effects(effects);
            }
            return;
        }
        migrate_persisted_attachments_in_storage(from, to, clear_from);
    }

    #[must_use]
    pub fn park_bucket_for_materialization(
        self,
        from: &ChatDraftKey,
        attempt: u64,
    ) -> Vec<PersistedStagedAttachment> {
        if let Some((persisted, effects)) = self.store.try_update_value(|store| {
            store.park_bucket_for_materialization(from, attempt, load_persisted_for_chat_key)
        }) {
            self.apply_effects(effects);
            return persisted;
        }
        let persisted = load_persisted_for_chat_key(from);
        update_chat_draft_extras(
            from.role,
            &from.project_id,
            from.conversation_id,
            |extras| {
                extras.attachments.clear();
            },
        );
        persisted
    }

    pub fn migrate_detached_materialization_bucket(
        self,
        project_id: &str,
        attempt: u64,
        to: &ChatDraftKey,
        fallback_detached: &[PersistedStagedAttachment],
    ) {
        let same_live_project = !self.store.is_disposed()
            && self.scope_id.try_get_untracked().as_deref() == Some(project_id);
        if same_live_project {
            if let Some(effects) = self.store.try_update_value(|store| {
                store.migrate_detached_materialization_bucket(
                    project_id,
                    attempt,
                    to,
                    fallback_detached,
                    load_persisted_for_chat_key,
                )
            }) {
                self.apply_effects(effects);
            }
            return;
        }
        prepend_persisted_attachments_in_storage(to, fallback_detached);
    }

    pub fn discard_detached_materialization_bucket(
        self,
        project_id: &str,
        attempt: u64,
        fallback_detached: &[PersistedStagedAttachment],
    ) {
        if let Some(effects) = self.store.try_update_value(|store| {
            store.discard_detached_materialization_bucket(project_id, attempt, fallback_detached)
        }) {
            self.apply_effects(effects);
            return;
        }
        for item in fallback_detached {
            if item.is_valid() {
                delete_server_attachment_bg((self.endpoint.delete)(
                    &item.scope_id,
                    &item.server_id,
                ));
            }
        }
    }

    pub fn delete_chat_bucket(self, key: &ChatDraftKey) {
        let persisted_on_disk = load_persisted_for_chat_key(key);
        if let Some(effects) = self
            .store
            .try_update_value(|store| store.delete_bucket(key, persisted_on_disk.clone()))
        {
            self.apply_effects(effects);
            return;
        }
        for item in persisted_on_disk {
            if item.is_valid() {
                delete_server_attachment_bg((self.endpoint.delete)(
                    &item.scope_id,
                    &item.server_id,
                ));
            }
        }
        update_chat_draft_extras(key.role, &key.project_id, key.conversation_id, |extras| {
            extras.attachments.clear();
        });
    }

    pub fn discard_server_attachments(
        self,
        scope_id: &str,
        attachments: Vec<ManagerAttachmentUploadResponse>,
    ) {
        if scope_id.is_empty() {
            return;
        }
        for attachment in attachments {
            delete_server_attachment_bg((self.endpoint.delete)(scope_id, &attachment.id));
        }
    }

    pub fn reset_for_project_switch(self, next_scope_id: &str) {
        if let Some(effects) = self
            .store
            .try_update_value(|store| store.reset_for_project_switch(next_scope_id))
        {
            self.apply_effects(effects);
        }
    }

    fn cleanup_on_unmount(self) {
        if let Some(effects) = self
            .store
            .try_update_value(StagedAttachmentBucketStore::cleanup_on_unmount)
        {
            self.apply_effects(effects);
        } else {
            drop(self.in_flight.try_update_value(std::mem::take));
        }
    }

    fn apply_effects(self, effects: BucketMutationEffects) {
        if !effects.abort_local_ids.is_empty()
            && self
                .in_flight
                .try_update_value(|map| {
                    for local_id in &effects.abort_local_ids {
                        drop(map.remove(local_id));
                    }
                })
                .is_none()
        {
            web_sys::console::debug_1(&"staged attachment store disposed".into());
        }
        for url in &effects.revoke_blob_urls {
            revoke_blob_url(url);
        }
        for url in effects.delete_server_urls {
            delete_server_attachment_bg(url);
        }
        for (chat_key, persisted) in effects.persist_buckets {
            update_chat_draft_extras(
                chat_key.role,
                &chat_key.project_id,
                chat_key.conversation_id,
                |extras| {
                    extras.attachments = persisted;
                },
            );
        }
        if effects.active_items_changed && !self.items.is_disposed() {
            let next_items = self
                .store
                .try_with_value(|store| store.active_items().to_vec())
                .unwrap_or_default();
            self.items.set(next_items);
        }
        if !effects.verify_server_items.is_empty() {
            self.spawn_server_checks(effects.verify_server_items);
        }
    }

    fn spawn_server_checks(self, checks: Vec<ServerAttachmentCheck>) {
        for check in checks {
            spawn_local(async move {
                if !matches!(api::check_url_exists(&check.url).await, Ok(false)) {
                    return;
                }
                if !self.store.is_disposed()
                    && let Some(Some(effects)) = self.store.try_update_value(|store| {
                        store.mark_server_attachment_missing(
                            &check.bucket,
                            check.local_id,
                            &check.scope_id,
                            &check.server_id,
                        )
                    })
                {
                    let became_active_change = effects.active_items_changed;
                    self.apply_effects(effects);
                    if became_active_change && !self.last_announcement.is_disposed() {
                        self.last_announcement
                            .set(String::from(MISSING_SERVER_FILE_MESSAGE));
                    }
                    return;
                }
                if let AttachmentBucketKey::Chat(chat_key) = check.bucket {
                    remove_persisted_attachment_from_storage(
                        &chat_key,
                        &check.scope_id,
                        &check.server_id,
                    );
                }
            });
        }
    }

    fn start_file_upload(self, scope_id: &str, url: &str, file: &File) {
        let mime = file.type_();
        let file_name = resolve_display_name(&file.name(), &mime);
        let raw_size = file.size().max(0.0);
        let size_bytes = float_to_u64(raw_size);
        let is_image = is_image_file(&mime, &file_name);
        let preview_url = is_image
            .then(|| create_object_url(file))
            .flatten()
            .map(AttachmentPreviewUrl::ObjectBlob);

        let Some((local_id, begin_effects)) = self
            .store
            .try_update_value(|store| {
                store.begin_upload(
                    file_name.clone(),
                    size_bytes,
                    raw_size,
                    is_image,
                    preview_url.clone(),
                )
            })
            .flatten()
        else {
            if let Some(AttachmentPreviewUrl::ObjectBlob(blob_url)) = preview_url {
                revoke_blob_url(&blob_url);
            }
            if !self.store.is_disposed() {
                self.notify_wait_for_chat();
            }
            return;
        };
        self.apply_effects(begin_effects);

        let upload_scope_id = scope_id.to_owned();
        let toast_name = file_name.clone();
        match StreamingFileUpload::send::<ManagerAttachmentUploadResponse>(
            url,
            file,
            &file_name,
            move |loaded, total| self.handle_progress(local_id, loaded, total),
            move |outcome| self.handle_finished(local_id, &upload_scope_id, &toast_name, outcome),
        ) {
            Ok(upload) => {
                if self
                    .in_flight
                    .try_update_value(|map| drop(map.insert(local_id, upload)))
                    .is_none()
                {
                    web_sys::console::debug_1(&"staged attachment store disposed".into());
                }
            }
            Err(err) => {
                self.handle_finished(local_id, scope_id, &file_name, Err(err));
            }
        }
    }

    fn handle_progress(self, local_id: u64, loaded: f64, total: f64) {
        if self.items.is_disposed() {
            return;
        }
        if let Some(effects) = self
            .store
            .try_update_value(|store| store.update_progress(local_id, loaded, total))
        {
            self.apply_effects(effects);
        }
    }

    fn handle_finished(
        self,
        local_id: u64,
        upload_scope_id: &str,
        file_name: &str,
        outcome: Result<ManagerAttachmentUploadResponse, ClientApiError>,
    ) {
        drop(
            self.in_flight
                .try_update_value(|map| map.remove(&local_id))
                .flatten(),
        );
        if self.store.is_disposed() {
            if let Ok(resp) = outcome
                && !upload_scope_id.is_empty()
            {
                delete_server_attachment_bg((self.endpoint.delete)(upload_scope_id, &resp.id));
            }
            return;
        }
        let error_message = outcome.as_ref().err().map(ToString::to_string);
        let mapped = outcome.map_err(|err| err.to_string());
        let Some(result) = self
            .store
            .try_update_value(|store| store.finish_upload(local_id, upload_scope_id, mapped))
        else {
            return;
        };
        self.apply_effects(result.effects);
        if result.attached {
            if result.is_active && !self.last_announcement.is_disposed() {
                self.last_announcement.set(format!("{file_name} attached"));
            }
        } else if result.failed
            && let Some(message) = error_message
        {
            if result.is_active && !self.last_announcement.is_disposed() {
                self.last_announcement
                    .set(format!("{file_name} failed to upload: {message}"));
            }
            if !self.items.is_disposed() {
                self.show_toast
                    .run((format!("{file_name}: {message}"), true));
            }
        }
    }
}

fn load_persisted_for_chat_key(key: &ChatDraftKey) -> Vec<PersistedStagedAttachment> {
    load_chat_draft_extras(key.role, &key.project_id, key.conversation_id).attachments
}

fn server_response_to_persisted(
    scope_id: &str,
    attachment: ManagerAttachmentUploadResponse,
) -> PersistedStagedAttachment {
    let is_image = is_image_file("", &attachment.name);
    PersistedStagedAttachment {
        scope_id: scope_id.to_owned(),
        server_id: attachment.id,
        file_name: attachment.name.clone(),
        server_name: attachment.name,
        size_bytes: attachment.size_bytes,
        is_image,
    }
}

pub fn merge_persisted_attachments(
    first: &[PersistedStagedAttachment],
    second: &[PersistedStagedAttachment],
) -> Vec<PersistedStagedAttachment> {
    let mut merged = Vec::with_capacity(first.len() + second.len());
    for item in first.iter().chain(second.iter()) {
        if item.is_valid()
            && !merged.iter().any(|existing: &PersistedStagedAttachment| {
                existing.scope_id == item.scope_id && existing.server_id == item.server_id
            })
        {
            merged.push(item.clone());
        }
    }
    merged
}

fn prepend_persisted_attachments_in_storage(
    key: &ChatDraftKey,
    prepended: &[PersistedStagedAttachment],
) {
    if prepended.is_empty() {
        return;
    }
    update_chat_draft_extras(key.role, &key.project_id, key.conversation_id, |extras| {
        extras.attachments = merge_persisted_attachments(prepended, &extras.attachments);
    });
}

fn migrate_persisted_attachments_in_storage(
    from: &ChatDraftKey,
    to: &ChatDraftKey,
    clear_from: bool,
) {
    if !clear_from {
        return;
    }
    let stored_from = load_persisted_for_chat_key(from);
    update_chat_draft_extras(
        from.role,
        &from.project_id,
        from.conversation_id,
        |extras| {
            extras.attachments.clear();
        },
    );
    prepend_persisted_attachments_in_storage(to, &stored_from);
}

fn verify_persisted_in_storage(
    key: &ChatDraftKey,
    persisted: Vec<PersistedStagedAttachment>,
    preview_fn: fn(&str, &str) -> String,
) {
    for item in persisted {
        if !item.is_valid() {
            continue;
        }
        let url = preview_fn(&item.scope_id, &item.server_id);
        let key = key.clone();
        spawn_local(async move {
            if matches!(api::check_url_exists(&url).await, Ok(false)) {
                remove_persisted_attachment_from_storage(&key, &item.scope_id, &item.server_id);
            }
        });
    }
}

fn remove_persisted_attachment_from_storage(key: &ChatDraftKey, scope_id: &str, server_id: &str) {
    update_chat_draft_extras(key.role, &key.project_id, key.conversation_id, |extras| {
        extras
            .attachments
            .retain(|entry| !(entry.scope_id == scope_id && entry.server_id == server_id));
    });
}

pub fn build_restored_staged_attachment(
    local_id: u64,
    persisted: PersistedStagedAttachment,
    preview_url_fn: Option<fn(&str, &str) -> String>,
) -> PendingStagedAttachment {
    let preview_url = persisted
        .is_image
        .then(|| {
            preview_url_fn.map(|build| {
                AttachmentPreviewUrl::Server(build(&persisted.scope_id, &persisted.server_id))
            })
        })
        .flatten();
    PendingStagedAttachment {
        local_id,
        file_name: persisted.file_name,
        size_bytes: persisted.size_bytes,
        is_image: persisted.is_image,
        preview_url,
        status: StagedAttachmentStatus::Ready {
            scope_id: persisted.scope_id,
            server_id: persisted.server_id,
            server_name: persisted.server_name,
        },
    }
}

pub fn build_ready_server_attachment(
    local_id: u64,
    scope_id: &str,
    attachment: ManagerAttachmentUploadResponse,
    preview_url_fn: Option<fn(&str, &str) -> String>,
) -> PendingStagedAttachment {
    let is_image = is_image_file("", &attachment.name);
    let preview_url = is_image
        .then(|| {
            preview_url_fn
                .map(|build| AttachmentPreviewUrl::Server(build(scope_id, &attachment.id)))
        })
        .flatten();
    PendingStagedAttachment {
        local_id,
        file_name: attachment.name.clone(),
        size_bytes: attachment.size_bytes,
        is_image,
        preview_url,
        status: StagedAttachmentStatus::Ready {
            scope_id: scope_id.to_owned(),
            server_id: attachment.id,
            server_name: attachment.name,
        },
    }
}

pub fn prepend_restored_attachments(
    existing: &mut Vec<PendingStagedAttachment>,
    mut restored: Vec<PendingStagedAttachment>,
) {
    if restored.is_empty() {
        return;
    }
    let restored_targets: HashSet<(String, String)> = restored
        .iter()
        .filter_map(|item| {
            item.status
                .server_target()
                .map(|(scope, id)| (scope.to_owned(), id.to_owned()))
        })
        .collect();
    for item in existing.drain(..) {
        let duplicate = item.status.server_target().is_some_and(|(scope, id)| {
            restored_targets.contains(&(scope.to_owned(), id.to_owned()))
        });
        if !duplicate {
            restored.push(item);
        }
    }
    *existing = restored;
}

#[must_use]
pub fn should_intercept_paste(file_names: &[&str], plain_text: Option<&str>) -> bool {
    if file_names.is_empty() {
        return false;
    }
    let Some(text) = plain_text else {
        return true;
    };
    if text.is_empty() {
        return true;
    }
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return false;
    }
    lines
        .iter()
        .all(|line| is_file_reference_line(line, file_names))
}

fn is_file_reference_line(raw: &str, file_names: &[&str]) -> bool {
    let trimmed = raw
        .strip_prefix('"')
        .and_then(|inner| inner.strip_suffix('"'))
        .unwrap_or(raw)
        .trim();
    if trimmed.is_empty() || trimmed.contains('\t') {
        return false;
    }
    if trimmed
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file://"))
    {
        return trimmed
            .get(7..)
            .is_some_and(|rest| file_uri_matches_pasted_file(rest, file_names));
    }
    if matches_pasted_name(trimmed, file_names) {
        return true;
    }
    if is_absolute_file_path(trimmed)
        && let Some(basename) = path_basename(trimmed)
    {
        return matches_pasted_name(basename, file_names);
    }
    false
}

fn matches_pasted_name(candidate: &str, file_names: &[&str]) -> bool {
    !candidate.is_empty()
        && file_names
            .iter()
            .any(|name| !name.is_empty() && *name == candidate)
}

fn file_uri_matches_pasted_file(uri_body: &str, file_names: &[&str]) -> bool {
    let path_part = uri_body.split(['?', '#']).next().unwrap_or("");
    let Some(raw_basename) = path_basename(path_part) else {
        return false;
    };
    if matches_pasted_name(raw_basename, file_names) {
        return true;
    }
    percent_decode_utf8(raw_basename)
        .is_some_and(|decoded| matches_pasted_name(&decoded, file_names))
}

fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%' {
            let hi = decode_hex_nibble(*bytes.get(idx + 1)?)?;
            let lo = decode_hex_nibble(*bytes.get(idx + 2)?)?;
            out.push((hi << 4) | lo);
            idx += 3;
        } else {
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8(out).ok()
}

const fn decode_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn is_absolute_file_path(candidate: &str) -> bool {
    if candidate.starts_with('/') && candidate.len() > 1 {
        return true;
    }
    if candidate.starts_with("\\\\") && candidate.len() > 2 {
        return true;
    }
    let bytes = candidate.as_bytes();
    bytes.len() > 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

fn path_basename(path: &str) -> Option<&str> {
    let trimmed = path.trim_end_matches(['/', '\\']);
    let last = trimmed.rsplit(['/', '\\']).next()?;
    (!last.is_empty()).then_some(last)
}

pub fn attach_picked_files(
    file_picker_ref: &NodeRef<Input>,
    attachments: StagedAttachmentController,
    disabled: bool,
) {
    let Some(picker) = file_picker_ref.get_untracked() else {
        return;
    };
    let files = picker
        .files()
        .map(|list| file_list_items(&list))
        .unwrap_or_default();
    picker.set_value("");
    if !disabled {
        attachments.attach_files(files);
    }
}

pub fn handle_staged_paste(
    attachments: StagedAttachmentController,
    disabled: Memo<bool>,
    event: &ClipboardEvent,
) {
    if disabled.get_untracked() {
        event.prevent_default();
        return;
    }
    let Some(transfer) = event.clipboard_data() else {
        return;
    };
    let plain_text = transfer.get_data("text/plain").ok();
    let files = read_clipboard_files(&transfer);
    let names: Vec<String> = files.iter().map(File::name).collect();
    let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();
    if should_intercept_paste(&name_refs, plain_text.as_deref()) {
        event.prevent_default();
        attachments.attach_files(files);
    }
}

pub fn handle_staged_drop(
    drop_state: DragDropState,
    attachments: StagedAttachmentController,
    disabled: Memo<bool>,
    event: &DragEvent,
) {
    let Some(dropped) = drop_state.handle_drop(event) else {
        return;
    };
    if disabled.get_untracked() {
        return;
    }
    if dropped.has_folders {
        attachments.report_folders_skipped();
    }
    attachments.attach_files(dropped.files);
}

pub fn read_clipboard_files(transfer: &DataTransfer) -> Vec<File> {
    let from_files = transfer
        .files()
        .map(|list| file_list_items(&list))
        .unwrap_or_default();
    if !from_files.is_empty() {
        return from_files;
    }
    DroppedItems::read(&transfer.items()).files
}

#[must_use]
pub const fn send_block_reason(has_uploading: bool, has_failed: bool) -> Option<&'static str> {
    if has_uploading {
        Some("Wait for uploads to finish")
    } else if has_failed {
        Some("Remove failed attachments before sending")
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileVisualKind {
    Code,
    Document,
    Generic,
}

#[must_use]
pub fn classify_file_kind(file_name: &str) -> FileVisualKind {
    let Some(ext) = file_extension_lower(file_name) else {
        return FileVisualKind::Generic;
    };
    match ext.as_str() {
        "rs" | "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "py" | "go" | "c" | "cc" | "cpp"
        | "h" | "hpp" | "java" | "kt" | "kts" | "nix" | "json" | "yaml" | "yml" | "toml"
        | "xml" | "html" | "css" | "scss" | "sql" | "sh" | "bash" | "zsh" | "lua" | "rb" => {
            FileVisualKind::Code
        }
        "md" | "markdown" | "txt" | "log" | "csv" | "tsv" | "pdf" | "rtf" | "doc" | "docx"
        | "org" | "rst" => FileVisualKind::Document,
        _ => FileVisualKind::Generic,
    }
}

#[must_use]
pub fn is_image_file(mime: &str, file_name: &str) -> bool {
    if is_safe_inline_image(mime) {
        return true;
    }
    matches!(
        file_extension_lower(file_name).as_deref(),
        Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "avif")
    )
}

#[must_use]
pub fn resolve_display_name(raw_name: &str, mime: &str) -> String {
    let trimmed = raw_name.trim();
    if !trimmed.is_empty() {
        return trimmed.to_owned();
    }
    let normalized = mime.trim().to_ascii_lowercase();
    let ext = match normalized.as_str() {
        "image/png" => Some("png"),
        "image/jpeg" => Some("jpg"),
        "image/webp" => Some("webp"),
        "image/gif" => Some("gif"),
        "image/avif" => Some("avif"),
        "image/svg+xml" => Some("svg"),
        "text/plain" => Some("txt"),
        "application/pdf" => Some("pdf"),
        _ => None,
    };
    match ext {
        Some(ext) if normalized.starts_with("image/") => format!("pasted-image.{ext}"),
        Some(ext) => format!("pasted-file.{ext}"),
        None if normalized.starts_with("image/") => String::from("pasted-image"),
        None => String::from("pasted-file"),
    }
}

#[must_use]
pub fn format_file_size(bytes: u64) -> String {
    if bytes < KB {
        return format!("{bytes} B");
    }
    if bytes < MB {
        return format_scaled_unit(bytes, KB, "KB", 10);
    }
    if bytes < GB {
        return format_scaled_unit(bytes, MB, "MB", 100);
    }
    format_scaled_unit(bytes, GB, "GB", 100)
}

fn format_scaled_unit(bytes: u64, unit: u64, suffix: &str, integer_threshold: u64) -> String {
    let whole = bytes / unit;
    if whole >= integer_threshold {
        let rounded = bytes.saturating_add(unit / 2) / unit;
        return format!("{rounded} {suffix}");
    }
    let tenths_total = (u128::from(bytes) * 10 + u128::from(unit / 2)) / u128::from(unit);
    let whole_part = tenths_total / 10;
    let frac_part = tenths_total % 10;
    if frac_part == 0 {
        format!("{whole_part} {suffix}")
    } else {
        format!("{whole_part}.{frac_part} {suffix}")
    }
}

fn file_extension_lower(file_name: &str) -> Option<String> {
    let dot = file_name.rfind('.')?;
    if dot == 0 || dot + 1 >= file_name.len() {
        return None;
    }
    Some(file_name[dot + 1..].to_ascii_lowercase())
}

fn create_object_url(file: &File) -> Option<String> {
    match Url::create_object_url_with_blob(file) {
        Ok(url) => Some(url),
        Err(err) => {
            web_sys::console::warn_2(&"attachment preview URL creation failed".into(), &err);
            None
        }
    }
}

fn revoke_blob_url(url: &str) {
    if let Err(err) = Url::revoke_object_url(url) {
        web_sys::console::warn_2(&"attachment preview URL revoke failed".into(), &err);
    }
}

fn revoke_item_preview(item: &PendingStagedAttachment) {
    if let Some(AttachmentPreviewUrl::ObjectBlob(url)) = &item.preview_url {
        revoke_blob_url(url);
    }
}

fn delete_server_attachment_bg(url: String) {
    spawn_local(async move {
        if let Err(err) = api::delete_resource(&url).await {
            web_sys::console::warn_1(&format!("staged attachment delete failed: {err}").into());
        }
    });
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::ManagerAttachmentUploadResponse;

    use super::{
        AttachmentPreviewUrl, FileVisualKind, PendingStagedAttachment, StagedAttachmentStatus,
        build_ready_server_attachment, build_restored_staged_attachment, classify_file_kind,
        format_file_size, is_image_file, prepend_restored_attachments, resolve_display_name,
        send_block_reason, should_intercept_paste,
    };
    use crate::client_state::PersistedStagedAttachment;

    fn sample_ready_item(local_id: u64, name: &str) -> PendingStagedAttachment {
        PendingStagedAttachment {
            local_id,
            file_name: String::from(name),
            size_bytes: 128,
            is_image: true,
            preview_url: Some(AttachmentPreviewUrl::ObjectBlob(format!(
                "blob:preview-{local_id}"
            ))),
            status: StagedAttachmentStatus::Ready {
                scope_id: String::from("proj-1"),
                server_id: format!("srv-{local_id}"),
                server_name: String::from(name),
            },
        }
    }

    #[test]
    fn prepends_restored_attachments_in_original_order_ahead_of_newer_items() {
        let mut current = vec![
            sample_ready_item(3, "newer-a.png"),
            sample_ready_item(4, "newer-b.png"),
        ];
        let restored = vec![
            sample_ready_item(1, "failed-a.png"),
            sample_ready_item(2, "failed-b.png"),
        ];

        prepend_restored_attachments(&mut current, restored);

        let ids: Vec<u64> = current.iter().map(|item| item.local_id).collect();
        assert_eq!(ids, vec![1, 2, 3, 4]);
        assert_eq!(
            current[0].preview_url,
            Some(AttachmentPreviewUrl::ObjectBlob(String::from(
                "blob:preview-1"
            )))
        );
        assert_eq!(
            current[1].preview_url,
            Some(AttachmentPreviewUrl::ObjectBlob(String::from(
                "blob:preview-2"
            )))
        );

        prepend_restored_attachments(&mut current, Vec::new());
        let ids_after_noop: Vec<u64> = current.iter().map(|item| item.local_id).collect();
        assert_eq!(ids_after_noop, vec![1, 2, 3, 4]);
    }

    #[test]
    fn builds_ready_server_attachment_and_restored_attachment_with_server_preview_urls() {
        fn preview(scope: &str, id: &str) -> String {
            format!("/api/projects/{scope}/manager/attachments/{id}")
        }

        let item = build_ready_server_attachment(
            7,
            "proj-target",
            ManagerAttachmentUploadResponse {
                id: String::from("upload-uuid"),
                name: String::from("shot.png"),
                size_bytes: 4096,
            },
            Some(preview),
        );
        assert_eq!(item.local_id, 7);
        assert_eq!(item.file_name, "shot.png");
        assert_eq!(item.size_bytes, 4096);
        assert!(item.is_image);
        assert_eq!(
            item.preview_url,
            Some(AttachmentPreviewUrl::Server(String::from(
                "/api/projects/proj-target/manager/attachments/upload-uuid"
            )))
        );
        assert_eq!(
            item.status.server_target(),
            Some(("proj-target", "upload-uuid"))
        );

        let restored_doc = build_restored_staged_attachment(
            8,
            PersistedStagedAttachment {
                scope_id: String::from("proj-target"),
                server_id: String::from("doc-uuid"),
                file_name: String::from("spec.pdf"),
                server_name: String::from("spec.pdf"),
                size_bytes: 512,
                is_image: false,
            },
            Some(preview),
        );
        assert_eq!(restored_doc.preview_url, None);
    }

    #[test]
    fn paste_gating_intercepts_screenshots_and_file_manager_copies_but_preserves_text() {
        assert!(should_intercept_paste(&[""], None));
        assert!(should_intercept_paste(&["image.png"], Some("")));
        assert!(should_intercept_paste(&["report.pdf"], Some("report.pdf")));
        assert!(should_intercept_paste(
            &["a.png", "b.pdf"],
            Some("a.png\nb.pdf")
        ));
        assert!(should_intercept_paste(
            &["my doc.pdf"],
            Some("/home/alice/Downloads/my doc.pdf")
        ));
        assert!(should_intercept_paste(
            &["my doc.pdf"],
            Some("file:///home/alice/Downloads/my%20doc.pdf\n")
        ));
        assert!(should_intercept_paste(
            &["日本語.png"],
            Some("file:///home/alice/%E6%97%A5%E6%9C%AC%E8%AA%9E.png")
        ));
        assert!(should_intercept_paste(
            &["shot.png"],
            Some("\"C:\\Users\\alice\\shot.png\"")
        ));
        assert!(!should_intercept_paste(
            &["shot.png"],
            Some("file:///home/alice/other.txt")
        ));
        assert!(!should_intercept_paste(
            &[""],
            Some("file:///home/alice/other.txt")
        ));
        assert!(!should_intercept_paste(&["shot.png"], Some("éééééééé")));
        assert!(!should_intercept_paste(&["shot.png"], Some("日本語テスト")));
        assert!(!should_intercept_paste(&["shot.png"], Some("🚀🎉✨🔥💡")));
        assert!(!should_intercept_paste(&["image.png"], Some("A1\tB1")));
        assert!(!should_intercept_paste(
            &["image.png"],
            Some("/api/v1/users")
        ));
        assert!(!should_intercept_paste(&["image.png"], Some(" ")));
        assert!(!should_intercept_paste(&[], None));
        assert!(!should_intercept_paste(&[], Some("")));
        assert!(!should_intercept_paste(&[], Some("hello")));
        assert!(!should_intercept_paste(&[], Some("/home/alice/report.pdf")));
    }

    #[test]
    fn formats_file_sizes_cleanly() {
        assert_eq!(format_file_size(0), "0 B");
        assert_eq!(format_file_size(512), "512 B");
        assert_eq!(format_file_size(1024), "1 KB");
        assert_eq!(format_file_size(1536), "1.5 KB");
        assert_eq!(format_file_size(24 * 1024), "24 KB");
        assert_eq!(format_file_size(1_887_437), "1.8 MB");
        assert_eq!(format_file_size(120 * 1024 * 1024), "120 MB");
        assert_eq!(format_file_size(1_610_612_736), "1.5 GB");
    }

    #[test]
    fn detects_images_and_file_kinds() {
        assert!(is_image_file("image/png", "clipboard"));
        assert!(is_image_file("image/avif", "clipboard"));
        assert!(is_image_file("", "photo.JPG"));
        assert!(is_image_file("", "hero.avif"));
        assert!(is_image_file("application/octet-stream", "banner.webp"));
        assert!(!is_image_file("image/svg+xml", "icon.svg"));
        assert!(!is_image_file("application/pdf", "spec.pdf"));
        assert!(!is_image_file("text/plain", "notes.txt"));

        assert_eq!(classify_file_kind("main.rs"), FileVisualKind::Code);
        assert_eq!(classify_file_kind("config.JSON"), FileVisualKind::Code);
        assert_eq!(classify_file_kind("notes.md"), FileVisualKind::Document);
        assert_eq!(
            classify_file_kind("archive.tar.gz"),
            FileVisualKind::Generic
        );
        assert_eq!(classify_file_kind(".env"), FileVisualKind::Generic);
    }

    #[test]
    fn resolves_fallback_names_for_pasted_blobs() {
        assert_eq!(resolve_display_name("shot.png", "image/png"), "shot.png");
        assert_eq!(resolve_display_name("   ", "image/png"), "pasted-image.png");
        assert_eq!(resolve_display_name("", "image/jpeg"), "pasted-image.jpg");
        assert_eq!(resolve_display_name("", "image/avif"), "pasted-image.avif");
        assert_eq!(
            resolve_display_name("", "application/pdf"),
            "pasted-file.pdf"
        );
        assert_eq!(resolve_display_name("", ""), "pasted-file");
    }

    #[test]
    fn computes_upload_percent_and_send_block_reasons() {
        let uploading = StagedAttachmentStatus::Uploading {
            bytes_sent: 640.0,
            bytes_total: 1000.0,
        };
        assert!(uploading.is_uploading());
        assert_eq!(uploading.uploaded_percent(), 64);

        let ready = StagedAttachmentStatus::Ready {
            scope_id: String::from("proj-1"),
            server_id: String::from("id-1"),
            server_name: String::from("a.png"),
        };
        assert!(ready.is_ready());
        assert_eq!(ready.uploaded_percent(), 100);
        assert_eq!(ready.server_id(), Some("id-1"));
        assert_eq!(ready.server_target(), Some(("proj-1", "id-1")));

        let failed = StagedAttachmentStatus::Failed {
            message: String::from("network error"),
        };
        assert!(failed.is_failed());
        assert_eq!(failed.uploaded_percent(), 0);

        assert_eq!(send_block_reason(false, false), None);
        assert_eq!(
            send_block_reason(true, false),
            Some("Wait for uploads to finish")
        );
        assert_eq!(
            send_block_reason(true, true),
            Some("Wait for uploads to finish")
        );
        assert_eq!(
            send_block_reason(false, true),
            Some("Remove failed attachments before sending")
        );
    }
}
