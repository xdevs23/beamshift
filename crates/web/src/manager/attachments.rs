// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;

use beamshift_contracts::ManagerAttachmentUploadResponse;
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::{DataTransfer, File, Url};

use crate::api::{self, ClientApiError, encode_path_segment};
use crate::attachment_drop::DroppedItems;
use crate::attachments::{StreamingFileUpload, whole_percent};
use crate::attachments_ui::file_list_items;
use crate::float_convert::float_to_u64;
use crate::icons::{
    IconAlertCircle, IconBraces, IconClose, IconFile, IconFileText, IconLoaderCircle, IconUpload,
};

const KB: u64 = 1024;
const MB: u64 = KB * 1024;
const GB: u64 = MB * 1024;

#[derive(Debug, Clone, PartialEq)]
pub enum ManagerAttachmentStatus {
    Uploading {
        bytes_sent: f64,
        bytes_total: f64,
    },
    Ready {
        project_id: String,
        server_id: String,
        server_name: String,
    },
    Failed {
        message: String,
    },
}

impl ManagerAttachmentStatus {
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
                project_id,
                server_id,
                ..
            } => Some((project_id.as_str(), server_id.as_str())),
            Self::Uploading { .. } | Self::Failed { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PendingManagerAttachment {
    pub local_id: u64,
    pub file_name: String,
    pub size_bytes: u64,
    pub is_image: bool,
    pub preview_url: Option<String>,
    pub status: ManagerAttachmentStatus,
}

pub struct StagedSendAttachments {
    items: Vec<PendingManagerAttachment>,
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
    pub fn into_items(mut self) -> Vec<PendingManagerAttachment> {
        std::mem::take(&mut self.items)
    }

    pub fn discard_on_server(self) {
        for item in &self.items {
            if let Some((project_id, server_id)) = item.status.server_target()
                && !project_id.is_empty()
            {
                delete_server_attachment_bg(project_id.to_owned(), server_id.to_owned());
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
pub struct ManagerAttachments {
    pub items: RwSignal<Vec<PendingManagerAttachment>>,
    pub last_announcement: RwSignal<String>,
    project_id: Memo<String>,
    in_flight: StoredValue<HashMap<u64, StreamingFileUpload>, LocalStorage>,
    next_id: StoredValue<u64>,
    show_toast: Callback<(String, bool)>,
}

impl ManagerAttachments {
    pub fn new(project_id: Memo<String>, show_toast: Callback<(String, bool)>) -> Self {
        let items = RwSignal::new(Vec::<PendingManagerAttachment>::new());
        let last_announcement = RwSignal::new(String::new());
        let controller = Self {
            items,
            last_announcement,
            project_id,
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
        let Some(pid) = self
            .project_id
            .try_get_untracked()
            .filter(|pid| !pid.is_empty())
        else {
            return;
        };
        let url = format!(
            "/api/projects/{}/manager/attachments",
            encode_path_segment(&pid)
        );
        for file in files {
            self.start_file_upload(&pid, &url, &file);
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
            if let Some((pid, server_id)) = item.status.server_target()
                && !pid.is_empty()
            {
                delete_server_attachment_bg(pid.to_owned(), server_id.to_owned());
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
        StagedSendAttachments { items: taken }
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

    pub fn reset_for_project_switch(self) {
        self.clear_and_delete_unclaimed();
    }

    pub fn clear(self) {
        self.clear_and_delete_unclaimed();
    }

    fn clear_and_delete_unclaimed(self) {
        self.abort_all_in_flight();
        let removed = self.items.try_update(std::mem::take).unwrap_or_default();
        for item in removed {
            revoke_item_preview(&item);
            if let Some((pid, server_id)) = item.status.server_target()
                && !pid.is_empty()
            {
                delete_server_attachment_bg(pid.to_owned(), server_id.to_owned());
            }
        }
    }

    fn start_file_upload(self, project_id: &str, url: &str, file: &File) {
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
            list.push(PendingManagerAttachment {
                local_id,
                file_name: file_name.clone(),
                size_bytes,
                is_image,
                preview_url,
                status: ManagerAttachmentStatus::Uploading {
                    bytes_sent: 0.0,
                    bytes_total: raw_size,
                },
            });
        });

        let upload_project_id = project_id.to_owned();
        let toast_name = file_name.clone();
        match StreamingFileUpload::send::<ManagerAttachmentUploadResponse>(
            url,
            file,
            &file_name,
            move |loaded, total| self.handle_progress(local_id, loaded, total),
            move |outcome| self.handle_finished(local_id, &upload_project_id, &toast_name, outcome),
        ) {
            Ok(upload) => {
                if self
                    .in_flight
                    .try_update_value(|map| drop(map.insert(local_id, upload)))
                    .is_none()
                {
                    web_sys::console::debug_1(&"manager attachment store disposed".into());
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
                && let ManagerAttachmentStatus::Uploading {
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
        upload_project_id: &str,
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
                && !upload_project_id.is_empty()
            {
                delete_server_attachment_bg(upload_project_id.to_owned(), resp.id);
            }
            return;
        }
        match outcome {
            Ok(resp) => {
                let mut attached = false;
                self.items.update(|list| {
                    if let Some(item) = list.iter_mut().find(|entry| entry.local_id == local_id) {
                        item.size_bytes = resp.size_bytes;
                        item.status = ManagerAttachmentStatus::Ready {
                            project_id: upload_project_id.to_owned(),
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
                } else if !upload_project_id.is_empty() {
                    delete_server_attachment_bg(upload_project_id.to_owned(), resp.id);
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
                    item.status = ManagerAttachmentStatus::Failed {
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

pub fn prepend_restored_attachments(
    existing: &mut Vec<PendingManagerAttachment>,
    mut restored: Vec<PendingManagerAttachment>,
) {
    if restored.is_empty() {
        return;
    }
    restored.append(existing);
    *existing = restored;
}

#[must_use]
pub fn should_intercept_paste(has_files: bool, plain_text: Option<&str>) -> bool {
    has_files && plain_text.is_none_or(str::is_empty)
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
    let normalized = mime.trim().to_ascii_lowercase();
    if normalized.starts_with("image/") {
        return true;
    }
    matches!(
        file_extension_lower(file_name).as_deref(),
        Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "avif" | "bmp" | "ico" | "svg")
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

fn revoke_item_preview(item: &PendingManagerAttachment) {
    if let Some(url) = &item.preview_url
        && let Err(err) = Url::revoke_object_url(url)
    {
        web_sys::console::warn_2(&"attachment preview URL revoke failed".into(), &err);
    }
}

fn delete_server_attachment_bg(project_id: String, attachment_id: String) {
    spawn_local(async move {
        if let Err(err) = api::delete_manager_attachment(&project_id, &attachment_id).await {
            web_sys::console::warn_1(&format!("manager attachment delete failed: {err}").into());
        }
    });
}

#[component]
pub fn ComposerDropOverlay(active: ReadSignal<bool>) -> impl IntoView {
    view! {
        <Show when=move || active.get()>
            <div
                class="absolute inset-0 z-20 pointer-events-none p-2 rounded-[16px] bg-glass-sheet/90 backdrop-blur-md"
                aria-hidden="true"
            >
                <div class="w-full h-full rounded-[12px] border-2 border-dashed border-border-strong bg-active/45 shadow-[inset_0_1px_0_0_var(--specular)] flex items-center justify-center gap-2.5 text-[13.5px] font-medium text-text-strong motion-safe:animate-rise">
                    <span class="w-8 h-8 rounded-[9px] bg-surface-hi shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] grid place-items-center text-brand-text flex-none">
                        <IconUpload class="!w-4 !h-4" />
                    </span>
                    <span>"Drop files to attach"</span>
                </div>
            </div>
        </Show>
    }
}

#[component]
pub fn ManagerAttachmentStrip(
    attachments: ManagerAttachments,
    disabled: Memo<bool>,
) -> impl IntoView {
    view! {
        <span class="sr-only" role="status" aria-live="polite">
            {move || attachments.last_announcement.get()}
        </span>
        <Show when=move || attachments.has_any()>
            <div class="flex flex-wrap items-end gap-2">
                <For
                    each=move || attachments.items.get()
                    key=|item| item.local_id
                    let:item
                >
                    <AttachmentCard
                        local_id=item.local_id
                        file_name=item.file_name
                        initial_size=item.size_bytes
                        is_image=item.is_image
                        preview_url=item.preview_url
                        attachments=attachments
                        disabled=disabled
                    />
                </For>
            </div>
        </Show>
    }
}

type LiveAttachmentState = Memo<Option<(u64, ManagerAttachmentStatus)>>;

fn live_is_uploading(live_state: LiveAttachmentState) -> bool {
    live_state.with(|state| state.as_ref().is_some_and(|(_, st)| st.is_uploading()))
}

fn live_is_failed(live_state: LiveAttachmentState) -> bool {
    live_state.with(|state| state.as_ref().is_some_and(|(_, st)| st.is_failed()))
}

#[component]
fn AttachmentCard(
    local_id: u64,
    file_name: String,
    initial_size: u64,
    is_image: bool,
    preview_url: Option<String>,
    attachments: ManagerAttachments,
    disabled: Memo<bool>,
) -> impl IntoView {
    let live_state = Memo::new(move |_| {
        attachments.items.with(|list| {
            list.iter()
                .find(|entry| entry.local_id == local_id)
                .map(|entry| (entry.size_bytes, entry.status.clone()))
        })
    });
    match (is_image, preview_url) {
        (true, Some(url)) => view! {
            <ImageAttachmentCard
                local_id=local_id
                file_name=file_name
                initial_size=initial_size
                preview_url=url
                live_state=live_state
                attachments=attachments
                disabled=disabled
            />
        }
        .into_any(),
        _ => view! {
            <FileAttachmentCard
                local_id=local_id
                file_name=file_name
                initial_size=initial_size
                live_state=live_state
                attachments=attachments
                disabled=disabled
            />
        }
        .into_any(),
    }
}

#[component]
fn AttachmentRemoveButton(
    local_id: u64,
    file_name: String,
    live_state: LiveAttachmentState,
    attachments: ManagerAttachments,
    disabled: Memo<bool>,
    class: &'static str,
    icon_class: &'static str,
) -> impl IntoView {
    view! {
        <button
            type="button"
            disabled=move || disabled.get()
            aria-label=move || {
                if live_is_uploading(live_state) {
                    format!("Cancel upload of {file_name}")
                } else {
                    format!("Remove {file_name}")
                }
            }
            title=move || {
                if live_is_uploading(live_state) {
                    "Cancel upload"
                } else {
                    "Remove attachment"
                }
            }
            class=class
            on:click=move |event| {
                event.stop_propagation();
                if !disabled.get_untracked() {
                    attachments.remove(local_id);
                }
            }
        >
            <IconClose class=icon_class />
        </button>
    }
}

#[component]
fn AttachmentProgressBar(
    file_name: String,
    percent: u8,
    track_class: &'static str,
) -> impl IntoView {
    view! {
        <div
            role="progressbar"
            aria-valuemin="0"
            aria-valuemax="100"
            aria-valuenow=percent.to_string()
            aria-label=format!("Uploading {file_name}")
            class=track_class
        >
            <div
                class="h-full bg-brand transition-[width] duration-100"
                style=format!("width: {percent}%;")
            ></div>
        </div>
    }
}

fn card_tooltip(file_name: &str, status: Option<&ManagerAttachmentStatus>) -> String {
    match status {
        Some(ManagerAttachmentStatus::Failed { message }) => format!("{file_name} — {message}"),
        Some(ManagerAttachmentStatus::Ready { server_name, .. }) if server_name != file_name => {
            format!("{file_name} ({server_name})")
        }
        _ => file_name.to_owned(),
    }
}

#[component]
fn ImageAttachmentCard(
    local_id: u64,
    file_name: String,
    initial_size: u64,
    preview_url: String,
    live_state: LiveAttachmentState,
    attachments: ManagerAttachments,
    disabled: Memo<bool>,
) -> impl IntoView {
    let title_name = file_name.clone();
    let label_name = file_name.clone();
    let progress_name = file_name.clone();
    let remove_name = file_name.clone();

    view! {
        <div
            class=move || live_state.with(|s| image_card_class(s.as_ref().map(|(_, st)| st)))
            title=move || {
                live_state.with(|s| card_tooltip(&title_name, s.as_ref().map(|(_, st)| st)))
            }
        >
            <img
                src=preview_url
                alt=file_name
                draggable="false"
                class="w-full h-full object-cover block"
            />

            <div class="absolute inset-x-0 bottom-0 px-1.5 pt-4 pb-1 bg-gradient-to-t from-black/80 via-black/45 to-transparent text-white pointer-events-none">
                <div class="text-[10.5px] font-medium leading-tight truncate">{label_name}</div>
                <div class="text-[9.5px] text-white/75 leading-tight tabular-nums">
                    {move || {
                        let bytes = live_state.with(|s| s.as_ref().map_or(initial_size, |(b, _)| *b));
                        format_file_size(bytes)
                    }}
                </div>
            </div>

            {move || {
                live_state.with(|s| match s.as_ref().map(|(_, st)| st) {
                    Some(status @ ManagerAttachmentStatus::Uploading { .. }) => {
                        let pct = status.uploaded_percent();
                        view! {
                            <div class="absolute inset-0 bg-canvas/60 backdrop-blur-[3px] flex flex-col items-center justify-center gap-1 px-2 pointer-events-none">
                                <IconLoaderCircle class="!w-4 !h-4 animate-spin text-text-strong" />
                                <span class="text-[11px] font-semibold tabular-nums text-text-strong">
                                    {format!("{pct}%")}
                                </span>
                                <AttachmentProgressBar
                                    file_name=progress_name.clone()
                                    percent=pct
                                    track_class="w-full h-[3px] rounded-full bg-bar-track overflow-hidden"
                                />
                            </div>
                        }
                        .into_any()
                    }
                    Some(ManagerAttachmentStatus::Failed { message }) => {
                        let reason = message.clone();
                        view! {
                            <div
                                class="absolute inset-0 bg-danger-bg/90 backdrop-blur-[2px] flex flex-col items-center justify-center gap-0.5 px-1.5 text-danger-text text-center pointer-events-none"
                                role="alert"
                            >
                                <IconAlertCircle class="!w-3.5 !h-3.5 flex-none" />
                                <span class="text-[10px] font-semibold leading-tight">"Failed"</span>
                                <span class="text-[9px] leading-tight line-clamp-2 [overflow-wrap:anywhere] opacity-90">
                                    {reason}
                                </span>
                            </div>
                        }
                        .into_any()
                    }
                    _ => ().into_any(),
                })
            }}

            <AttachmentRemoveButton
                local_id=local_id
                file_name=remove_name
                live_state=live_state
                attachments=attachments
                disabled=disabled
                class="absolute top-1 right-1 z-10 w-5 h-5 rounded-full bg-glass-sheet/90 backdrop-blur-md shadow-[inset_0_0_0_1px_var(--border-strong),0_2px_6px_var(--shade)] grid place-items-center text-text-muted hover:bg-danger-bg hover:text-danger-text opacity-90 group-hover:opacity-100 group-focus-within:opacity-100 focus-visible:opacity-100 max-md:opacity-100 cursor-pointer disabled:opacity-45 disabled:cursor-default transition-all"
                icon_class="!w-3 !h-3 [stroke-width:2.2]"
            />
        </div>
    }
}

#[component]
fn FileAttachmentCard(
    local_id: u64,
    file_name: String,
    initial_size: u64,
    live_state: LiveAttachmentState,
    attachments: ManagerAttachments,
    disabled: Memo<bool>,
) -> impl IntoView {
    let visual_kind = classify_file_kind(&file_name);
    let title_name = file_name.clone();
    let progress_name = file_name.clone();
    let remove_name = file_name.clone();

    view! {
        <div
            class=move || live_state.with(|s| file_card_class(s.as_ref().map(|(_, st)| st)))
            title=move || {
                live_state.with(|s| card_tooltip(&title_name, s.as_ref().map(|(_, st)| st)))
            }
        >
            <span class=move || {
                if live_is_failed(live_state) {
                    "w-8 h-8 rounded-[8px] flex-none grid place-items-center bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)]"
                } else {
                    "w-8 h-8 rounded-[8px] flex-none grid place-items-center bg-active text-text-strong shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)]"
                }
            }>
                {move || {
                    live_state.with(|s| match s.as_ref().map(|(_, st)| st) {
                        Some(ManagerAttachmentStatus::Failed { .. }) => {
                            view! { <IconAlertCircle class="!w-4 !h-4" /> }.into_any()
                        }
                        Some(ManagerAttachmentStatus::Uploading { .. }) => {
                            view! { <IconLoaderCircle class="!w-4 !h-4 animate-spin" /> }.into_any()
                        }
                        _ => render_file_kind_icon(visual_kind),
                    })
                }}
            </span>

            <div class="flex-1 min-w-0 flex flex-col justify-center gap-0.5">
                <span class="text-[12.5px] font-medium text-text-strong truncate leading-tight">
                    {file_name}
                </span>
                <span class=move || {
                    if live_is_failed(live_state) {
                        "text-[11px] text-danger-text truncate leading-tight"
                    } else {
                        "text-[11px] text-text-muted truncate leading-tight tabular-nums"
                    }
                }>
                    {move || {
                        live_state.with(|s| match s.as_ref() {
                            Some((_, status @ ManagerAttachmentStatus::Uploading { .. })) => {
                                format!("Uploading · {}%", status.uploaded_percent())
                            }
                            Some((_, ManagerAttachmentStatus::Failed { message })) => {
                                message.clone()
                            }
                            Some((bytes, ManagerAttachmentStatus::Ready { .. })) => {
                                format_file_size(*bytes)
                            }
                            None => format_file_size(initial_size),
                        })
                    }}
                </span>
            </div>

            <AttachmentRemoveButton
                local_id=local_id
                file_name=remove_name
                live_state=live_state
                attachments=attachments
                disabled=disabled
                class="w-6 h-6 rounded-[7px] grid place-items-center text-text-muted hover:bg-danger-bg hover:text-danger-text flex-none cursor-pointer disabled:opacity-45 disabled:cursor-default transition-colors"
                icon_class="!w-3 !h-3 [stroke-width:2]"
            />

            {move || {
                live_state.with(|s| match s.as_ref().map(|(_, st)| st) {
                    Some(status @ ManagerAttachmentStatus::Uploading { .. }) => {
                        let pct = status.uploaded_percent();
                        view! {
                            <AttachmentProgressBar
                                file_name=progress_name.clone()
                                percent=pct
                                track_class="absolute inset-x-0 bottom-0 h-[2px] bg-bar-track pointer-events-none"
                            />
                        }
                        .into_any()
                    }
                    _ => ().into_any(),
                })
            }}
        </div>
    }
}

fn render_file_kind_icon(kind: FileVisualKind) -> AnyView {
    match kind {
        FileVisualKind::Code => view! { <IconBraces class="!w-4 !h-4" /> }.into_any(),
        FileVisualKind::Document => view! { <IconFileText class="!w-4 !h-4" /> }.into_any(),
        FileVisualKind::Generic => view! { <IconFile class="!w-4 !h-4" /> }.into_any(),
    }
}

const fn image_card_class(status: Option<&ManagerAttachmentStatus>) -> &'static str {
    match status {
        Some(ManagerAttachmentStatus::Failed { .. }) => {
            "group relative w-[82px] h-[82px] rounded-[11px] overflow-hidden bg-surface-hi shadow-[inset_0_0_0_1.5px_var(--danger-ring),0_6px_18px_-10px_var(--shade)] flex-none select-none transition-shadow"
        }
        Some(ManagerAttachmentStatus::Uploading { .. }) => {
            "group relative w-[82px] h-[82px] rounded-[11px] overflow-hidden bg-surface-hi shadow-[inset_0_1px_0_0_var(--card-specular),inset_0_0_0_1px_var(--border-strong),0_6px_18px_-10px_var(--shade)] flex-none select-none transition-shadow"
        }
        _ => {
            "group relative w-[82px] h-[82px] rounded-[11px] overflow-hidden bg-surface-hi shadow-[inset_0_1px_0_0_var(--card-specular),inset_0_0_0_1px_var(--card-border),0_6px_18px_-10px_var(--shade)] flex-none select-none transition-shadow"
        }
    }
}

const fn file_card_class(status: Option<&ManagerAttachmentStatus>) -> &'static str {
    match status {
        Some(ManagerAttachmentStatus::Failed { .. }) => {
            "group relative min-w-[168px] max-w-[232px] h-[54px] rounded-[11px] overflow-hidden bg-danger-bg/40 backdrop-blur-md shadow-[inset_0_0_0_1.5px_var(--danger-ring),0_6px_18px_-12px_var(--shade)] flex items-center gap-2.5 pl-2.5 pr-1.5 py-2 flex-none transition-shadow"
        }
        _ => {
            "group relative min-w-[168px] max-w-[232px] h-[54px] rounded-[11px] overflow-hidden bg-surface-hi/90 backdrop-blur-md shadow-[inset_0_1px_0_0_var(--card-specular),inset_0_0_0_1px_var(--card-border),0_6px_18px_-12px_var(--shade)] flex items-center gap-2.5 pl-2.5 pr-1.5 py-2 flex-none transition-shadow"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        FileVisualKind, ManagerAttachmentStatus, PendingManagerAttachment, classify_file_kind,
        format_file_size, is_image_file, prepend_restored_attachments, resolve_display_name,
        send_block_reason, should_intercept_paste,
    };

    fn sample_ready_item(local_id: u64, name: &str) -> PendingManagerAttachment {
        PendingManagerAttachment {
            local_id,
            file_name: String::from(name),
            size_bytes: 128,
            is_image: true,
            preview_url: Some(format!("blob:preview-{local_id}")),
            status: ManagerAttachmentStatus::Ready {
                project_id: String::from("proj-1"),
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
    fn paste_gating_intercepts_files_only_without_plain_text() {
        assert!(should_intercept_paste(true, None));
        assert!(should_intercept_paste(true, Some("")));
        assert!(!should_intercept_paste(true, Some("A1\tB1")));
        assert!(!should_intercept_paste(true, Some(" ")));
        assert!(!should_intercept_paste(false, None));
        assert!(!should_intercept_paste(false, Some("")));
        assert!(!should_intercept_paste(false, Some("hello")));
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
        assert!(is_image_file("", "photo.JPG"));
        assert!(is_image_file("application/octet-stream", "banner.webp"));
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
        assert_eq!(
            resolve_display_name("", "application/pdf"),
            "pasted-file.pdf"
        );
        assert_eq!(resolve_display_name("", ""), "pasted-file");
    }

    #[test]
    fn computes_upload_percent_and_send_block_reasons() {
        let uploading = ManagerAttachmentStatus::Uploading {
            bytes_sent: 640.0,
            bytes_total: 1000.0,
        };
        assert!(uploading.is_uploading());
        assert_eq!(uploading.uploaded_percent(), 64);

        let ready = ManagerAttachmentStatus::Ready {
            project_id: String::from("proj-1"),
            server_id: String::from("id-1"),
            server_name: String::from("a.png"),
        };
        assert!(ready.is_ready());
        assert_eq!(ready.uploaded_percent(), 100);
        assert_eq!(ready.server_id(), Some("id-1"));
        assert_eq!(ready.server_target(), Some(("proj-1", "id-1")));

        let failed = ManagerAttachmentStatus::Failed {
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
