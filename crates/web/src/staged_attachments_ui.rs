// SPDX-License-Identifier: AGPL-3.0-only

use leptos::portal::Portal;
use leptos::prelude::*;

use crate::attachment_blocks::{AttachmentImageLightbox, LightboxTarget};
use crate::attachments::UploadProgressHealth;
use crate::icons::{
    IconAlertCircle, IconBraces, IconClose, IconFile, IconFileText, IconRefreshCw, IconUpload,
};
use crate::spinner::Spinner;
use crate::staged_attachments::{
    AttachmentPreviewUrl, FileVisualKind, PendingStagedAttachment, StagedAttachmentController,
    StagedAttachmentStatus, classify_file_kind, format_file_size,
};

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
pub fn StagedAttachmentStrip(
    attachments: StagedAttachmentController,
    disabled: Memo<bool>,
) -> impl IntoView {
    let lightbox = RwSignal::new(Option::<LightboxTarget>::None);
    let close_lightbox_for_removed_preview = Effect::new(move |_| {
        let preview_removed = attachments.items.with(|items| {
            lightbox.with_untracked(|target| {
                target
                    .as_ref()
                    .is_some_and(|open| !has_preview(items, &open.inline_url))
            })
        });
        if preview_removed {
            lightbox.set(None);
        }
    });
    on_cleanup(move || close_lightbox_for_removed_preview.stop());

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
                        lightbox=lightbox
                    />
                </For>
            </div>
        </Show>
        <Portal>
            <AttachmentImageLightbox target=lightbox />
        </Portal>
    }
}

fn has_preview(items: &[PendingStagedAttachment], url: &str) -> bool {
    items
        .iter()
        .filter_map(|item| item.preview_url.as_ref())
        .any(|preview| preview.as_str() == url)
}

type LiveAttachmentState = Memo<Option<(u64, StagedAttachmentStatus)>>;

fn live_is_uploading(live_state: LiveAttachmentState) -> bool {
    live_state.with(|state| state.as_ref().is_some_and(|(_, st)| st.is_uploading()))
}

fn live_is_failed(live_state: LiveAttachmentState) -> bool {
    live_state.with(|state| state.as_ref().is_some_and(|(_, st)| st.is_failed()))
}

fn live_is_stalled(live_state: LiveAttachmentState) -> bool {
    live_state.with(|state| state.as_ref().is_some_and(|(_, st)| st.is_stalled()))
}

#[component]
fn AttachmentCard(
    local_id: u64,
    file_name: String,
    initial_size: u64,
    is_image: bool,
    preview_url: Option<AttachmentPreviewUrl>,
    attachments: StagedAttachmentController,
    disabled: Memo<bool>,
    lightbox: RwSignal<Option<LightboxTarget>>,
) -> impl IntoView {
    let live_state = Memo::new(move |_| {
        attachments.items.with(|list| {
            list.iter()
                .find(|entry| entry.local_id == local_id)
                .map(|entry| (entry.size_bytes, entry.status.clone()))
        })
    });
    match (is_image, preview_url) {
        (true, Some(url)) => {
            let is_server_preview = matches!(url, AttachmentPreviewUrl::Server(_));
            view! {
                <ImageAttachmentCard
                    local_id=local_id
                    file_name=file_name
                    initial_size=initial_size
                    preview_url=url.into_string()
                    is_server_preview=is_server_preview
                    live_state=live_state
                    attachments=attachments
                    disabled=disabled
                    lightbox=lightbox
                />
            }
            .into_any()
        }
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
    attachments: StagedAttachmentController,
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
fn AttachmentRetryButton(
    local_id: u64,
    file_name: String,
    live_state: LiveAttachmentState,
    attachments: StagedAttachmentController,
    disabled: Memo<bool>,
    #[prop(optional)] label: Option<&'static str>,
) -> impl IntoView {
    view! {
        <button
            type="button"
            disabled=move || disabled.get()
            aria-label=format!("Retry upload of {file_name}")
            title="Retry upload"
            class=move || {
                if live_is_stalled(live_state) {
                    "relative before:absolute before:-inset-x-1.5 before:-inset-y-2.5 pointer-events-auto h-6 min-w-6 px-1.5 rounded-[7px] inline-flex items-center justify-center gap-1 flex-none text-[10.5px] font-semibold leading-none bg-warn-bg text-warn shadow-[inset_0_0_0_1px_var(--warn-ring)] hover:bg-hover focus-visible:outline-2 focus-visible:outline-focus cursor-pointer disabled:opacity-45 disabled:cursor-default transition-colors"
                } else {
                    "relative before:absolute before:-inset-x-1.5 before:-inset-y-2.5 pointer-events-auto h-6 min-w-6 px-1.5 rounded-[7px] inline-flex items-center justify-center gap-1 flex-none text-[10.5px] font-semibold leading-none bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] hover:bg-hover focus-visible:outline-2 focus-visible:outline-focus cursor-pointer disabled:opacity-45 disabled:cursor-default transition-colors"
                }
            }
            on:click=move |event| {
                event.stop_propagation();
                if !disabled.get_untracked() {
                    attachments.retry(local_id);
                }
            }
        >
            <IconRefreshCw class="!w-3 !h-3 [stroke-width:2.2]" />
            {label.map(|text| view! { <span>{text}</span> })}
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

fn card_tooltip(file_name: &str, status: Option<&StagedAttachmentStatus>) -> String {
    match status {
        Some(StagedAttachmentStatus::Failed { message }) => format!("{file_name} — {message}"),
        Some(StagedAttachmentStatus::Uploading {
            health: UploadProgressHealth::Stalled,
            ..
        }) => format!("{file_name} — upload stalled"),
        Some(StagedAttachmentStatus::Ready { server_name, .. }) if server_name != file_name => {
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
    is_server_preview: bool,
    live_state: LiveAttachmentState,
    attachments: StagedAttachmentController,
    disabled: Memo<bool>,
    lightbox: RwSignal<Option<LightboxTarget>>,
) -> impl IntoView {
    let title_name = file_name.clone();
    let label_name = file_name.clone();
    let status_name = file_name.clone();
    let remove_name = file_name.clone();
    let size_label = Memo::new(move |_| {
        format_file_size(
            live_state.with(|state| state.as_ref().map_or(initial_size, |(bytes, _)| *bytes)),
        )
    });

    view! {
        <div
            class=move || live_state.with(|s| image_card_class(s.as_ref().map(|(_, st)| st)))
            title=move || {
                live_state.with(|s| card_tooltip(&title_name, s.as_ref().map(|(_, st)| st)))
            }
        >
            <ImagePreviewButton
                file_name=file_name
                preview_url=preview_url
                size_label=size_label
                lightbox=lightbox
                on_load_error=Callback::new(move |()| {
                    if is_server_preview {
                        attachments.verify_active_attachment_preview(local_id);
                    }
                })
            />

            <div class="absolute inset-x-0 bottom-0 px-1.5 pt-4 pb-1 bg-gradient-to-t from-black/80 via-black/45 to-transparent text-white pointer-events-none">
                <div class="text-[10.5px] font-medium leading-tight truncate">{label_name}</div>
                <div class="text-[9.5px] text-white/75 leading-tight tabular-nums">
                    {move || size_label.get()}
                </div>
            </div>

            <ImageUploadOverlay
                local_id=local_id
                file_name=status_name
                live_state=live_state
                attachments=attachments
                disabled=disabled
            />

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
fn ImagePreviewButton(
    file_name: String,
    preview_url: String,
    size_label: Memo<String>,
    lightbox: RwSignal<Option<LightboxTarget>>,
    on_load_error: Callback<()>,
) -> impl IntoView {
    let aria_label = format!("Preview {file_name}");
    let alt_text = file_name.clone();
    let image_url = preview_url.clone();

    view! {
        <button
            type="button"
            aria-label=aria_label
            class="absolute inset-0 w-full h-full rounded-[inherit] overflow-hidden cursor-zoom-in focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-focus"
            on:click=move |event| {
                event.stop_propagation();
                lightbox.set(Some(LightboxTarget {
                    inline_url: preview_url.clone(),
                    download_url: preview_url.clone(),
                    display_name: file_name.clone(),
                    size_label: size_label.get_untracked(),
                }));
            }
        >
            <img
                src=image_url
                alt=alt_text
                draggable="false"
                class="w-full h-full object-cover block"
                on:error=move |_| on_load_error.run(())
            />
        </button>
    }
}

#[component]
fn ImageUploadOverlay(
    local_id: u64,
    file_name: String,
    live_state: LiveAttachmentState,
    attachments: StagedAttachmentController,
    disabled: Memo<bool>,
) -> impl IntoView {
    let file_name = StoredValue::new(file_name);
    let render_retry = move || {
        view! {
            <AttachmentRetryButton
                local_id=local_id
                file_name=file_name.get_value()
                live_state=live_state
                attachments=attachments
                disabled=disabled
                label="Retry"
            />
        }
    };

    move || {
        live_state.with(|state| match state.as_ref().map(|(_, status)| status) {
            Some(StagedAttachmentStatus::Queued { .. }) => view! {
                <div class="absolute inset-0 rounded-[inherit] bg-canvas/60 backdrop-blur-[3px] flex items-center justify-center px-2 pointer-events-none">
                    <span class="text-[11px] font-semibold text-text-strong">"Queued"</span>
                </div>
            }
            .into_any(),
            Some(StagedAttachmentStatus::Uploading {
                health: UploadProgressHealth::Stalled,
                ..
            }) => view! {
                <div class="absolute inset-0 rounded-[inherit] bg-canvas/85 backdrop-blur-[3px] shadow-[inset_0_0_0_1.5px_var(--warn-ring)] flex flex-col items-center justify-center gap-1 px-1.5 text-warn text-center pointer-events-none">
                    <IconAlertCircle class="!w-3.5 !h-3.5 flex-none" />
                    <span class="text-[10.5px] font-semibold leading-tight">"Stalled"</span>
                    {attachments.can_retry(local_id).then(render_retry)}
                </div>
            }
            .into_any(),
            Some(status @ StagedAttachmentStatus::Uploading { .. }) => {
                let percent = status.uploaded_percent();
                view! {
                    <div class="absolute inset-0 rounded-[inherit] bg-canvas/60 backdrop-blur-[3px] flex flex-col items-center justify-center gap-1 px-2 pointer-events-none">
                        <Spinner class="!w-4 !h-4 text-text-strong" />
                        <span class="text-[11px] font-semibold tabular-nums text-text-strong">
                            {format!("{percent}%")}
                        </span>
                        <AttachmentProgressBar
                            file_name=file_name.get_value()
                            percent=percent
                            track_class="w-full h-[3px] rounded-full bg-bar-track overflow-hidden"
                        />
                    </div>
                }
                .into_any()
            }
            Some(StagedAttachmentStatus::Failed { message }) => {
                let can_retry = attachments.can_retry(local_id);
                let reason_class = if can_retry {
                    "sr-only"
                } else {
                    "text-[9px] leading-tight line-clamp-2 [overflow-wrap:anywhere] opacity-90"
                };
                view! {
                    <div class="absolute inset-0 rounded-[inherit] bg-canvas/85 backdrop-blur-[3px] shadow-[inset_0_0_0_1.5px_var(--danger-ring)] flex flex-col items-center justify-center gap-1 px-1.5 text-danger-text text-center pointer-events-none">
                        <IconAlertCircle class="!w-3.5 !h-3.5 flex-none" />
                        <div role="alert" class="flex flex-col gap-0.5">
                            <span class="text-[10px] font-semibold leading-tight">"Failed"</span>
                            <span class=reason_class>{message.clone()}</span>
                        </div>
                        {can_retry.then(render_retry)}
                    </div>
                }
                .into_any()
            }
            _ => ().into_any(),
        })
    }
}

#[component]
fn FileAttachmentCard(
    local_id: u64,
    file_name: String,
    initial_size: u64,
    live_state: LiveAttachmentState,
    attachments: StagedAttachmentController,
    disabled: Memo<bool>,
) -> impl IntoView {
    let visual_kind = classify_file_kind(&file_name);
    let title_name = file_name.clone();
    let progress_name = file_name.clone();
    let remove_name = file_name.clone();
    let retry_name = file_name.clone();

    view! {
        <div
            class=move || live_state.with(|s| file_card_class(s.as_ref().map(|(_, st)| st)))
            title=move || {
                live_state.with(|s| card_tooltip(&title_name, s.as_ref().map(|(_, st)| st)))
            }
        >
            <FileStatusIcon visual_kind=visual_kind live_state=live_state />

            <div class="flex-1 min-w-0 flex flex-col justify-center gap-0.5">
                <span class="text-[12.5px] font-medium text-text-strong truncate leading-tight">
                    {file_name}
                </span>
                <span class=move || {
                    if live_is_failed(live_state) {
                        "text-[11px] text-danger-text truncate leading-tight"
                    } else if live_is_stalled(live_state) {
                        "text-[11px] font-medium text-warn truncate leading-tight tabular-nums"
                    } else {
                        "text-[11px] text-text-muted truncate leading-tight tabular-nums"
                    }
                }>
                    {move || live_state.with(|s| file_status_label(s.as_ref(), initial_size))}
                </span>
            </div>

            <Show when=move || {
                (live_is_stalled(live_state) || live_is_failed(live_state))
                    && attachments.can_retry(local_id)
            }>
                <AttachmentRetryButton
                    local_id=local_id
                    file_name=retry_name.clone()
                    live_state=live_state
                    attachments=attachments
                    disabled=disabled
                />
            </Show>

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
                    Some(status @ StagedAttachmentStatus::Uploading { .. }) => {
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

#[component]
fn FileStatusIcon(visual_kind: FileVisualKind, live_state: LiveAttachmentState) -> impl IntoView {
    view! {
        <span class=move || {
            if live_is_failed(live_state) {
                "w-8 h-8 rounded-[8px] flex-none grid place-items-center bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)]"
            } else if live_is_stalled(live_state) {
                "w-8 h-8 rounded-[8px] flex-none grid place-items-center bg-warn-bg text-warn shadow-[inset_0_0_0_1px_var(--warn-ring)]"
            } else {
                "w-8 h-8 rounded-[8px] flex-none grid place-items-center bg-active text-text-strong shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)]"
            }
        }>
            {move || {
                live_state.with(|s| match s.as_ref().map(|(_, st)| st) {
                    Some(
                        StagedAttachmentStatus::Failed { .. }
                        | StagedAttachmentStatus::Uploading {
                            health: UploadProgressHealth::Stalled,
                            ..
                        },
                    ) => view! { <IconAlertCircle class="!w-4 !h-4" /> }.into_any(),
                    Some(StagedAttachmentStatus::Uploading { .. }) => {
                        view! { <Spinner class="!w-4 !h-4" /> }.into_any()
                    }
                    _ => render_file_kind_icon(visual_kind),
                })
            }}
        </span>
    }
}

fn file_status_label(state: Option<&(u64, StagedAttachmentStatus)>, initial_size: u64) -> String {
    match state {
        Some((_, status @ StagedAttachmentStatus::Uploading { health, .. })) => {
            let percent = status.uploaded_percent();
            match health {
                UploadProgressHealth::Active => format!("Uploading · {percent}%"),
                UploadProgressHealth::Stalled => format!("Stalled · {percent}%"),
            }
        }
        Some((_, StagedAttachmentStatus::Queued { .. })) => String::from("Queued"),
        Some((_, StagedAttachmentStatus::Failed { message })) => message.clone(),
        Some((bytes, StagedAttachmentStatus::Ready { .. })) => format_file_size(*bytes),
        None => format_file_size(initial_size),
    }
}

pub fn render_file_kind_icon(kind: FileVisualKind) -> AnyView {
    match kind {
        FileVisualKind::Code => view! { <IconBraces class="!w-4 !h-4" /> }.into_any(),
        FileVisualKind::Document => view! { <IconFileText class="!w-4 !h-4" /> }.into_any(),
        FileVisualKind::Generic => view! { <IconFile class="!w-4 !h-4" /> }.into_any(),
    }
}

const fn image_card_class(status: Option<&StagedAttachmentStatus>) -> &'static str {
    match status {
        Some(StagedAttachmentStatus::Failed { .. }) => {
            "group relative w-[82px] h-[82px] rounded-[11px] overflow-hidden bg-surface-hi shadow-[inset_0_0_0_1.5px_var(--danger-ring),0_6px_18px_-10px_var(--shade)] flex-none select-none transition-shadow"
        }
        Some(StagedAttachmentStatus::Uploading {
            health: UploadProgressHealth::Stalled,
            ..
        }) => {
            "group relative w-[82px] h-[82px] rounded-[11px] overflow-hidden bg-surface-hi shadow-[inset_0_0_0_1.5px_var(--warn-ring),0_6px_18px_-10px_var(--shade)] flex-none select-none transition-shadow"
        }
        Some(StagedAttachmentStatus::Queued { .. } | StagedAttachmentStatus::Uploading { .. }) => {
            "group relative w-[82px] h-[82px] rounded-[11px] overflow-hidden bg-surface-hi shadow-[inset_0_1px_0_0_var(--card-specular),inset_0_0_0_1px_var(--border-strong),0_6px_18px_-10px_var(--shade)] flex-none select-none transition-shadow"
        }
        _ => {
            "group relative w-[82px] h-[82px] rounded-[11px] overflow-hidden bg-surface-hi shadow-[inset_0_1px_0_0_var(--card-specular),inset_0_0_0_1px_var(--card-border),0_6px_18px_-10px_var(--shade)] flex-none select-none transition-shadow"
        }
    }
}

const fn file_card_class(status: Option<&StagedAttachmentStatus>) -> &'static str {
    match status {
        Some(StagedAttachmentStatus::Failed { .. }) => {
            "group relative min-w-[168px] max-w-[232px] h-[54px] rounded-[11px] overflow-hidden bg-danger-bg/40 backdrop-blur-md shadow-[inset_0_0_0_1.5px_var(--danger-ring),0_6px_18px_-12px_var(--shade)] flex items-center gap-2.5 pl-2.5 pr-1.5 py-2 flex-none transition-shadow"
        }
        Some(StagedAttachmentStatus::Uploading {
            health: UploadProgressHealth::Stalled,
            ..
        }) => {
            "group relative min-w-[168px] max-w-[232px] h-[54px] rounded-[11px] overflow-hidden bg-surface-hi/90 backdrop-blur-md shadow-[inset_0_0_0_1.5px_var(--warn-ring),0_6px_18px_-12px_var(--shade)] flex items-center gap-2.5 pl-2.5 pr-1.5 py-2 flex-none transition-shadow"
        }
        _ => {
            "group relative min-w-[168px] max-w-[232px] h-[54px] rounded-[11px] overflow-hidden bg-surface-hi/90 backdrop-blur-md shadow-[inset_0_1px_0_0_var(--card-specular),inset_0_0_0_1px_var(--card-border),0_6px_18px_-12px_var(--shade)] flex items-center gap-2.5 pl-2.5 pr-1.5 py-2 flex-none transition-shadow"
        }
    }
}
