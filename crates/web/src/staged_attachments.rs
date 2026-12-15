// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;

use beamshift_contracts::{ManagerAttachmentUploadResponse, is_safe_inline_image};
use leptos::html::Input;
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::{ClipboardEvent, DataTransfer, DragEvent, File, Url};

use crate::api::{self, ClientApiError};
use crate::attachment_drop::{DragDropState, DroppedItems};
use crate::attachments::{StreamingFileUpload, whole_percent};
use crate::attachments_ui::file_list_items;
use crate::float_convert::float_to_u64;

const KB: u64 = 1024;
const MB: u64 = KB * 1024;
const GB: u64 = MB * 1024;

#[derive(Debug, Clone, Copy)]
pub struct StagedAttachmentEndpoint {
    pub upload_url: fn(&str) -> String,
    pub delete_url: fn(&str, &str) -> String,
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
    pub preview_url: Option<String>,
    pub status: StagedAttachmentStatus,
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
    in_flight: StoredValue<HashMap<u64, StreamingFileUpload>, LocalStorage>,
    next_id: StoredValue<u64>,
    show_toast: Callback<(String, bool)>,
}

impl StagedAttachmentController {
    pub fn new(
        scope_id: Memo<String>,
        endpoint: StagedAttachmentEndpoint,
        show_toast: Callback<(String, bool)>,
    ) -> Self {
        let items = RwSignal::new(Vec::<PendingStagedAttachment>::new());
        let last_announcement = RwSignal::new(String::new());
        let controller = Self {
            items,
            last_announcement,
            scope_id,
            endpoint,
            in_flight: StoredValue::new_local(HashMap::new()),
            next_id: StoredValue::new(0),
            show_toast,
        };
        on_cleanup(move || controller.clear_and_delete_unclaimed());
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
        let url = (self.endpoint.upload_url)(&scope);
        for file in files {
            self.start_file_upload(&scope, &url, &file);
        }
    }

    pub fn remove(self, local_id: u64) {
        self.abort_in_flight(local_id);
        let removed = self
            .items
            .try_update(|list| {
                let pos = list.iter().position(|item| item.local_id == local_id)?;
                Some(list.remove(pos))
            })
            .flatten();
        if let Some(item) = removed {
            revoke_item_preview(&item);
            if let Some((scope_id, server_id)) = item.status.server_target()
                && !scope_id.is_empty()
            {
                delete_server_attachment_bg((self.endpoint.delete_url)(scope_id, server_id));
            }
        }
    }

    pub fn report_folders_skipped(self) {
        self.show_toast
            .run((String::from("Folders can't be uploaded"), true));
    }

    #[must_use]
    pub fn take_ready_for_send(self) -> StagedSendAttachments {
        let mut taken = Vec::new();
        if !self.items.is_disposed() {
            self.items.update(|list| {
                let mut remaining = Vec::with_capacity(list.len());
                for item in list.drain(..) {
                    if item.status.is_ready() {
                        taken.push(item);
                    } else {
                        remaining.push(item);
                    }
                }
                *list = remaining;
            });
        }
        StagedSendAttachments {
            items: taken,
            delete_url: self.endpoint.delete_url,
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
        self.items.update(|list| {
            prepend_restored_attachments(list, restored);
        });
    }

    pub fn prepend_server_attachments(
        self,
        scope_id: &str,
        attachments: Vec<ManagerAttachmentUploadResponse>,
    ) {
        if attachments.is_empty() || scope_id.is_empty() {
            return;
        }
        if self.items.is_disposed() {
            self.discard_server_attachments(scope_id, attachments);
            return;
        }
        let mut restored = Vec::with_capacity(attachments.len());
        for attachment in attachments {
            let local_id = self
                .next_id
                .try_update_value(|seq| {
                    *seq = seq.wrapping_add(1);
                    *seq
                })
                .unwrap_or(0);
            if local_id == 0 {
                delete_server_attachment_bg((self.endpoint.delete_url)(scope_id, &attachment.id));
                continue;
            }
            restored.push(build_ready_server_attachment(
                local_id, scope_id, attachment,
            ));
        }
        self.items.update(|list| {
            prepend_restored_attachments(list, restored);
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
            delete_server_attachment_bg((self.endpoint.delete_url)(scope_id, &attachment.id));
        }
    }

    pub fn reset_for_project_switch(self, next_scope_id: &str) {
        self.abort_all_in_flight();
        let removed = self
            .items
            .try_update(|list| {
                let mut keep = Vec::new();
                let mut drop_list = Vec::new();
                for item in list.drain(..) {
                    if !next_scope_id.is_empty()
                        && item
                            .status
                            .server_target()
                            .is_some_and(|(scope, _)| scope == next_scope_id)
                    {
                        keep.push(item);
                    } else {
                        drop_list.push(item);
                    }
                }
                *list = keep;
                drop_list
            })
            .unwrap_or_default();
        for item in removed {
            revoke_item_preview(&item);
            if let Some((scope_id, server_id)) = item.status.server_target()
                && !scope_id.is_empty()
            {
                delete_server_attachment_bg((self.endpoint.delete_url)(scope_id, server_id));
            }
        }
    }

    pub fn clear(self) {
        self.clear_and_delete_unclaimed();
    }

    fn clear_and_delete_unclaimed(self) {
        self.abort_all_in_flight();
        let removed = self.items.try_update(std::mem::take).unwrap_or_default();
        for item in removed {
            revoke_item_preview(&item);
            if let Some((scope_id, server_id)) = item.status.server_target()
                && !scope_id.is_empty()
            {
                delete_server_attachment_bg((self.endpoint.delete_url)(scope_id, server_id));
            }
        }
    }

    fn start_file_upload(self, scope_id: &str, url: &str, file: &File) {
        let local_id = self
            .next_id
            .try_update_value(|seq| {
                *seq = seq.wrapping_add(1);
                *seq
            })
            .unwrap_or(0);
        if local_id == 0 {
            return;
        }
        let mime = file.type_();
        let file_name = resolve_display_name(&file.name(), &mime);
        let raw_size = file.size().max(0.0);
        let size_bytes = float_to_u64(raw_size);
        let is_image = is_image_file(&mime, &file_name);
        let preview_url = is_image.then(|| create_object_url(file)).flatten();

        self.items.update(|list| {
            list.push(PendingStagedAttachment {
                local_id,
                file_name: file_name.clone(),
                size_bytes,
                is_image,
                preview_url,
                status: StagedAttachmentStatus::Uploading {
                    bytes_sent: 0.0,
                    bytes_total: raw_size,
                },
            });
        });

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
                self.mark_failed(local_id, &file_name, &err);
            }
        }
    }

    fn handle_progress(self, local_id: u64, loaded: f64, total: f64) {
        if self.items.is_disposed() {
            return;
        }
        self.items.update(|list| {
            if let Some(item) = list.iter_mut().find(|entry| entry.local_id == local_id)
                && let StagedAttachmentStatus::Uploading {
                    bytes_sent,
                    bytes_total,
                } = &mut item.status
            {
                let safe_total = total.max(*bytes_total).max(loaded);
                *bytes_sent = loaded.clamp(0.0, safe_total);
                *bytes_total = safe_total;
            }
        });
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
        if self.items.is_disposed() {
            if let Ok(resp) = outcome
                && !upload_scope_id.is_empty()
            {
                delete_server_attachment_bg((self.endpoint.delete_url)(upload_scope_id, &resp.id));
            }
            return;
        }
        match outcome {
            Ok(resp) => {
                let mut attached = false;
                self.items.update(|list| {
                    if let Some(item) = list.iter_mut().find(|entry| entry.local_id == local_id) {
                        item.size_bytes = resp.size_bytes;
                        item.status = StagedAttachmentStatus::Ready {
                            scope_id: upload_scope_id.to_owned(),
                            server_id: resp.id.clone(),
                            server_name: resp.name.clone(),
                        };
                        attached = true;
                    }
                });
                if attached {
                    if !self.last_announcement.is_disposed() {
                        self.last_announcement.set(format!("{file_name} attached"));
                    }
                } else if !upload_scope_id.is_empty() {
                    delete_server_attachment_bg((self.endpoint.delete_url)(
                        upload_scope_id,
                        &resp.id,
                    ));
                }
            }
            Err(err) => {
                self.mark_failed(local_id, file_name, &err);
            }
        }
    }

    fn mark_failed(self, local_id: u64, file_name: &str, err: &ClientApiError) {
        let message = err.to_string();
        if !self.items.is_disposed() {
            self.items.update(|list| {
                if let Some(item) = list.iter_mut().find(|entry| entry.local_id == local_id) {
                    item.status = StagedAttachmentStatus::Failed {
                        message: message.clone(),
                    };
                }
            });
            if !self.last_announcement.is_disposed() {
                self.last_announcement
                    .set(format!("{file_name} failed to upload: {message}"));
            }
            self.show_toast
                .run((format!("{file_name}: {message}"), true));
        }
    }

    fn abort_in_flight(self, local_id: u64) {
        drop(
            self.in_flight
                .try_update_value(|map| map.remove(&local_id))
                .flatten(),
        );
    }

    fn abort_all_in_flight(self) {
        drop(self.in_flight.try_update_value(std::mem::take));
    }
}

pub fn build_ready_server_attachment(
    local_id: u64,
    scope_id: &str,
    attachment: ManagerAttachmentUploadResponse,
) -> PendingStagedAttachment {
    let is_image = is_image_file("", &attachment.name);
    PendingStagedAttachment {
        local_id,
        file_name: attachment.name.clone(),
        size_bytes: attachment.size_bytes,
        is_image,
        preview_url: None,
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
    restored.append(existing);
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

fn revoke_item_preview(item: &PendingStagedAttachment) {
    if let Some(url) = &item.preview_url
        && let Err(err) = Url::revoke_object_url(url)
    {
        web_sys::console::warn_2(&"attachment preview URL revoke failed".into(), &err);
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
        FileVisualKind, PendingStagedAttachment, StagedAttachmentStatus,
        build_ready_server_attachment, classify_file_kind, format_file_size, is_image_file,
        prepend_restored_attachments, resolve_display_name, send_block_reason,
        should_intercept_paste,
    };

    fn sample_ready_item(local_id: u64, name: &str) -> PendingStagedAttachment {
        PendingStagedAttachment {
            local_id,
            file_name: String::from(name),
            size_bytes: 128,
            is_image: true,
            preview_url: Some(format!("blob:preview-{local_id}")),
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
        assert_eq!(current[0].preview_url.as_deref(), Some("blob:preview-1"));
        assert_eq!(current[1].preview_url.as_deref(), Some("blob:preview-2"));

        prepend_restored_attachments(&mut current, Vec::new());
        let ids_after_noop: Vec<u64> = current.iter().map(|item| item.local_id).collect();
        assert_eq!(ids_after_noop, vec![1, 2, 3, 4]);
    }

    #[test]
    fn builds_ready_server_attachment_for_demoted_composer_chips() {
        let item = build_ready_server_attachment(
            7,
            "proj-target",
            ManagerAttachmentUploadResponse {
                id: String::from("upload-uuid"),
                name: String::from("shot.png"),
                size_bytes: 4096,
            },
        );
        assert_eq!(item.local_id, 7);
        assert_eq!(item.file_name, "shot.png");
        assert_eq!(item.size_bytes, 4096);
        assert!(item.is_image);
        assert_eq!(item.preview_url, None);
        assert_eq!(
            item.status.server_target(),
            Some(("proj-target", "upload-uuid"))
        );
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
