// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::AttachmentBlockDto;
use leptos::html::{Button, Div};
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::{Element, EventTarget, HtmlElement, KeyboardEvent};

use crate::api::encode_path_segment;
use crate::icons::{IconClose, IconDownload, IconPaperclip};
use crate::staged_attachments::{classify_file_kind, format_file_size};
use crate::staged_attachments_ui::render_file_kind_icon;

const LIGHTBOX_TABBABLE_SELECTOR: &str = "a[href], button:not([disabled]), input:not([disabled]), textarea:not([disabled]), select:not([disabled]), [tabindex]";

const BENTO_TILE_BASE_CLASS: &str = "group relative block w-full min-w-0 min-h-0 overflow-hidden rounded-[12px] bg-well shadow-[0_6px_18px_-12px_var(--shade)] hover:shadow-[0_10px_24px_-12px_var(--shade)] cursor-pointer text-left motion-safe:transition-shadow focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-focus";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BentoColumns {
    One,
    Two,
    Six,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BentoGridKind {
    Single,
    Pair,
    FeaturedTrio,
    Quad,
    FiveTile,
    MultiRow { count: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BentoTileHeight {
    Fill,
    Px108,
    Px112,
    Px120,
    Px140,
    Px172,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BentoTileSpec {
    col_span: usize,
    row_span: usize,
    height: BentoTileHeight,
}

impl BentoTileSpec {
    const fn class(self) -> &'static str {
        match (self.col_span, self.row_span, self.height) {
            (1, 2, BentoTileHeight::Fill) => "row-span-2 h-full",
            (1, 1, BentoTileHeight::Px172) => "h-[172px]",
            (3, 1, BentoTileHeight::Px140) => "col-span-3 h-[140px]",
            (2, 1, BentoTileHeight::Px108) => "col-span-2 h-[108px]",
            (6, 1, BentoTileHeight::Px120) => "col-span-6 h-[120px]",
            (3, 1, BentoTileHeight::Px120) => "col-span-3 h-[120px]",
            (2, 1, BentoTileHeight::Px112) => "col-span-2 h-[112px]",
            _ => "h-full",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BentoLayout {
    columns: BentoColumns,
    kind: BentoGridKind,
}

impl BentoLayout {
    const fn for_count(image_count: usize) -> Self {
        match image_count {
            0 | 1 => Self {
                columns: BentoColumns::One,
                kind: BentoGridKind::Single,
            },
            2 => Self {
                columns: BentoColumns::Two,
                kind: BentoGridKind::Pair,
            },
            3 => Self {
                columns: BentoColumns::Two,
                kind: BentoGridKind::FeaturedTrio,
            },
            4 => Self {
                columns: BentoColumns::Two,
                kind: BentoGridKind::Quad,
            },
            5 => Self {
                columns: BentoColumns::Six,
                kind: BentoGridKind::FiveTile,
            },
            count => Self {
                columns: BentoColumns::Six,
                kind: BentoGridKind::MultiRow { count },
            },
        }
    }

    const fn grid_class(self) -> &'static str {
        match (self.columns, self.kind) {
            (BentoColumns::One, _) => "grid grid-cols-1 w-[360px] max-w-full h-[220px]",
            (BentoColumns::Two, BentoGridKind::Pair) => {
                "grid grid-cols-2 gap-1.5 w-[440px] max-w-full"
            }
            (BentoColumns::Two, _) => {
                "grid grid-cols-2 grid-rows-2 gap-1.5 w-[460px] max-w-full h-[244px]"
            }
            (BentoColumns::Six, _) => "grid grid-cols-6 gap-1.5 w-[460px] max-w-full",
        }
    }

    const fn tile(self, index: usize) -> BentoTileSpec {
        match self.kind {
            BentoGridKind::Single | BentoGridKind::Quad => BentoTileSpec {
                col_span: 1,
                row_span: 1,
                height: BentoTileHeight::Fill,
            },
            BentoGridKind::Pair => BentoTileSpec {
                col_span: 1,
                row_span: 1,
                height: BentoTileHeight::Px172,
            },
            BentoGridKind::FeaturedTrio => {
                if index == 0 {
                    BentoTileSpec {
                        col_span: 1,
                        row_span: 2,
                        height: BentoTileHeight::Fill,
                    }
                } else {
                    BentoTileSpec {
                        col_span: 1,
                        row_span: 1,
                        height: BentoTileHeight::Fill,
                    }
                }
            }
            BentoGridKind::FiveTile => {
                if index < 2 {
                    BentoTileSpec {
                        col_span: 3,
                        row_span: 1,
                        height: BentoTileHeight::Px140,
                    }
                } else {
                    BentoTileSpec {
                        col_span: 2,
                        row_span: 1,
                        height: BentoTileHeight::Px108,
                    }
                }
            }
            BentoGridKind::MultiRow { count } => match count % 3 {
                1 if index + 1 == count => BentoTileSpec {
                    col_span: 6,
                    row_span: 1,
                    height: BentoTileHeight::Px120,
                },
                2 if index + 2 >= count => BentoTileSpec {
                    col_span: 3,
                    row_span: 1,
                    height: BentoTileHeight::Px120,
                },
                _ => BentoTileSpec {
                    col_span: 2,
                    row_span: 1,
                    height: BentoTileHeight::Px112,
                },
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentBlockItem {
    pub url_segment: String,
    pub display_name: String,
    pub size_bytes: u64,
    pub is_image: bool,
}

impl AttachmentBlockItem {
    #[must_use]
    pub fn from_storage_dto(dto: AttachmentBlockDto) -> Self {
        Self {
            url_segment: dto.storage_name,
            display_name: dto.display_name,
            size_bytes: dto.size_bytes,
            is_image: dto.is_image,
        }
    }

    #[must_use]
    pub fn from_id_and_dto(id: String, dto: AttachmentBlockDto) -> Self {
        Self {
            url_segment: id,
            display_name: dto.display_name,
            size_bytes: dto.size_bytes,
            is_image: dto.is_image,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LightboxTarget {
    inline_url: String,
    download_url: String,
    display_name: String,
    size_label: String,
}

#[must_use]
pub fn attachment_inline_url(base_url: &str, storage_name: &str) -> String {
    format!("{base_url}/{}", encode_path_segment(storage_name))
}

#[must_use]
pub fn attachment_download_url(base_url: &str, storage_name: &str) -> String {
    format!(
        "{base_url}/{}?download=1",
        encode_path_segment(storage_name)
    )
}

#[component]
pub fn AttachmentBlockList(
    attachments: Vec<AttachmentBlockItem>,
    base_url: Memo<Option<String>>,
    #[prop(optional)] align_end: bool,
) -> impl IntoView {
    let lightbox = RwSignal::new(Option::<LightboxTarget>::None);
    let (images, files): (Vec<_>, Vec<_>) = attachments.into_iter().partition(|item| item.is_image);
    let image_count = images.len();
    let has_images = image_count > 0;
    let has_files = !files.is_empty();
    let wrapper_class = if align_end {
        "flex flex-col items-end gap-2 max-w-full min-w-0"
    } else {
        "flex flex-col items-start gap-2 max-w-full min-w-0"
    };
    let file_list_class = if align_end {
        "flex flex-wrap justify-end gap-2 max-w-full min-w-0"
    } else {
        "flex flex-wrap justify-start gap-2 max-w-full min-w-0"
    };

    view! {
        <div class=wrapper_class>
            {has_images.then(|| {
                let layout = BentoLayout::for_count(image_count);
                view! {
                    <div class=layout.grid_class()>
                        {images
                            .into_iter()
                            .enumerate()
                            .map(|(index, attachment)| {
                                let tile_class = layout.tile(index).class();
                                view! {
                                    <ImageAttachmentBlockCard
                                        attachment=attachment
                                        base_url=base_url
                                        lightbox=lightbox
                                        tile_class=tile_class
                                    />
                                }
                            })
                            .collect_view()}
                    </div>
                }
            })}
            {has_files.then(|| {
                view! {
                    <div class=file_list_class>
                        {files
                            .into_iter()
                            .map(|attachment| {
                                view! {
                                    <FileAttachmentBlockCard
                                        attachment=attachment
                                        base_url=base_url
                                    />
                                }
                            })
                            .collect_view()}
                    </div>
                }
            })}
        </div>
        <AttachmentImageLightbox target=lightbox />
    }
}

#[component]
fn ImageAttachmentBlockCard(
    attachment: AttachmentBlockItem,
    base_url: Memo<Option<String>>,
    lightbox: RwSignal<Option<LightboxTarget>>,
    tile_class: &'static str,
) -> impl IntoView {
    let url_segment = StoredValue::new(attachment.url_segment);
    let display_name = StoredValue::new(attachment.display_name);
    let size_label = StoredValue::new(format_file_size(attachment.size_bytes));
    let inline_url = Memo::new(move |_| {
        base_url.with(|base| {
            base.as_deref()
                .map(|prefix| url_segment.with_value(|name| attachment_inline_url(prefix, name)))
        })
    });
    let download_url = Memo::new(move |_| {
        base_url.with(|base| {
            base.as_deref()
                .map(|prefix| url_segment.with_value(|name| attachment_download_url(prefix, name)))
        })
    });
    let button_class = format!("{BENTO_TILE_BASE_CLASS} {tile_class}");

    view! {
        <button
            type="button"
            class=button_class
            title=move || display_name.get_value()
            aria-label=move || format!("Preview {}", display_name.get_value())
            on:click=move |event| {
                event.stop_propagation();
                if let (Some(inline), Some(download)) =
                    (inline_url.get_untracked(), download_url.get_untracked())
                {
                    lightbox.set(Some(LightboxTarget {
                        inline_url: inline,
                        download_url: download,
                        display_name: display_name.get_value(),
                        size_label: size_label.get_value(),
                    }));
                }
            }
        >
            {move || {
                inline_url.get().map(|src| {
                    view! {
                        <img
                            src=src
                            alt=display_name.get_value()
                            loading="lazy"
                            class="w-full h-full object-cover block motion-safe:group-hover:scale-[1.02] motion-safe:transition-transform motion-safe:duration-150"
                        />
                    }
                })
            }}
            <span
                aria-hidden="true"
                class="pointer-events-none absolute inset-0 rounded-[inherit] shadow-[inset_0_1px_0_0_var(--card-specular),inset_0_0_0_1px_var(--border-strong)] group-hover:shadow-[inset_0_1px_0_0_var(--card-specular),inset_0_0_0_1px_var(--focus)] motion-safe:transition-shadow"
            ></span>
            <div class="pointer-events-none absolute inset-x-0 bottom-0 px-2.5 pt-5 pb-1.5 flex items-end justify-between gap-2 bg-gradient-to-t from-media-scrim-strong via-media-scrim-mid to-transparent">
                <span class="text-[11px] font-medium text-media-scrim-text truncate min-w-0 drop-shadow-sm">
                    {move || display_name.get_value()}
                </span>
                <span class="text-[10px] text-media-scrim-muted tabular-nums whitespace-nowrap flex-none">
                    {move || size_label.get_value()}
                </span>
            </div>
        </button>
    }
}

#[component]
fn FileAttachmentBlockCard(
    attachment: AttachmentBlockItem,
    base_url: Memo<Option<String>>,
) -> impl IntoView {
    let visual_kind = classify_file_kind(&attachment.display_name);
    let url_segment = StoredValue::new(attachment.url_segment);
    let display_name = StoredValue::new(attachment.display_name);
    let size_label = format_file_size(attachment.size_bytes);
    let download_url = Memo::new(move |_| {
        base_url.with(|base| {
            base.as_deref()
                .map(|prefix| url_segment.with_value(|name| attachment_download_url(prefix, name)))
        })
    });

    view! {
        <div
            class="min-w-[180px] max-w-[280px] rounded-[12px] bg-surface shadow-[inset_0_1px_0_0_var(--card-specular),inset_0_0_0_1px_var(--border-strong)] px-2.5 py-2 flex items-center gap-2.5 min-w-0"
            title=move || display_name.get_value()
        >
            <span class="w-8 h-8 rounded-[8px] flex-none grid place-items-center bg-active text-text-strong shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)]">
                {render_file_kind_icon(visual_kind)}
            </span>
            <div class="flex-1 min-w-0 flex flex-col justify-center gap-0.5">
                <span class="text-[12.5px] font-medium text-text-strong truncate leading-tight">
                    {move || display_name.get_value()}
                </span>
                <span class="text-[11px] text-text-muted tabular-nums leading-tight">
                    {size_label}
                </span>
            </div>
            {move || {
                download_url.get().map(|href| {
                    let dl_name = display_name.get_value();
                    let aria = format!("Download {dl_name}");
                    view! {
                        <a
                            href=href
                            download=dl_name
                            aria-label=aria
                            title="Download"
                            class="w-7 h-7 rounded-[8px] grid place-items-center text-text-muted hover:bg-hover hover:text-text-strong flex-none transition-colors"
                            on:click=move |event| event.stop_propagation()
                        >
                            <IconDownload class="!w-3.5 !h-3.5" />
                        </a>
                    }
                })
            }}
        </div>
    }
}

struct LightboxKeydownGuard {
    target: EventTarget,
    callback: Closure<dyn FnMut(KeyboardEvent)>,
}

impl Drop for LightboxKeydownGuard {
    fn drop(&mut self) {
        if let Err(err) = self.target.remove_event_listener_with_callback_and_bool(
            "keydown",
            self.callback.as_ref().unchecked_ref(),
            true,
        ) {
            web_sys::console::warn_2(&"lightbox keydown cleanup failed".into(), &err);
        }
    }
}

fn capture_active_html_element() -> Option<HtmlElement> {
    web_sys::window()
        .and_then(|window| window.document())
        .and_then(|doc| doc.active_element())
        .and_then(|el| el.dyn_into::<HtmlElement>().ok())
}

fn focus_html_element(el: &HtmlElement) {
    if let Err(err) = el.focus() {
        web_sys::console::warn_2(&"lightbox focus failed".into(), &err);
    }
}

fn collect_lightbox_tabbable(container: &Element) -> Vec<HtmlElement> {
    let Ok(nodes) = container.query_selector_all(LIGHTBOX_TABBABLE_SELECTOR) else {
        return Vec::new();
    };
    let mut result = Vec::new();
    for idx in 0..nodes.length() {
        if let Some(node) = nodes.item(idx)
            && let Ok(el) = node.dyn_into::<HtmlElement>()
            && el.tab_index() >= 0
        {
            result.push(el);
        }
    }
    result
}

fn trap_lightbox_tab(dialog_ref: NodeRef<Div>, backwards: bool) {
    let Some(dialog) = dialog_ref.try_get_untracked().flatten() else {
        return;
    };
    let container: &Element = dialog.as_ref();
    let tabbable = collect_lightbox_tabbable(container);
    if tabbable.is_empty() {
        let html_el: &HtmlElement = dialog.as_ref();
        focus_html_element(html_el);
        return;
    }
    let active = web_sys::window()
        .and_then(|window| window.document())
        .and_then(|doc| doc.active_element());
    let current_idx = active.as_ref().and_then(|el| {
        tabbable
            .iter()
            .position(|candidate| candidate.is_same_node(Some(el.as_ref())))
    });
    let next_idx = match (current_idx, backwards) {
        (Some(idx), false) => (idx + 1) % tabbable.len(),
        (Some(idx), true) => (idx + tabbable.len() - 1) % tabbable.len(),
        (None, false) => 0,
        (None, true) => tabbable.len() - 1,
    };
    focus_html_element(&tabbable[next_idx]);
}

fn attach_lightbox_keydown(
    target: RwSignal<Option<LightboxTarget>>,
    dialog_ref: NodeRef<Div>,
    on_close: Callback<()>,
) -> Option<LightboxKeydownGuard> {
    let window = web_sys::window()?;
    let event_target: EventTarget = window.into();
    let callback = Closure::<dyn FnMut(KeyboardEvent)>::new(move |event: KeyboardEvent| {
        if target.try_with_untracked(Option::is_none).unwrap_or(true) {
            return;
        }
        let key = event.key();
        if key == "Escape" {
            event.prevent_default();
            event.stop_propagation();
            event.stop_immediate_propagation();
            on_close.run(());
        } else if key == "Tab" {
            event.prevent_default();
            event.stop_propagation();
            event.stop_immediate_propagation();
            trap_lightbox_tab(dialog_ref, event.shift_key());
        }
    });
    match event_target.add_event_listener_with_callback_and_bool(
        "keydown",
        callback.as_ref().unchecked_ref(),
        true,
    ) {
        Ok(()) => Some(LightboxKeydownGuard {
            target: event_target,
            callback,
        }),
        Err(err) => {
            web_sys::console::warn_2(&"lightbox keydown attach failed".into(), &err);
            None
        }
    }
}

#[component]
fn AttachmentImageLightbox(target: RwSignal<Option<LightboxTarget>>) -> impl IntoView {
    let dialog_ref = NodeRef::<Div>::new();
    let close_btn_ref = NodeRef::<Button>::new();
    let return_focus = StoredValue::new_local(Option::<HtmlElement>::None);
    let listener = StoredValue::new_local(Option::<LightboxKeydownGuard>::None);

    let close_lightbox = Callback::new(move |()| {
        target.set(None);
        if let Some(previous) = return_focus.try_update_value(Option::take).flatten()
            && previous.is_connected()
        {
            focus_html_element(&previous);
        }
    });

    let sync_open = Effect::new(move |prev_open: Option<bool>| {
        let open = target.with(Option::is_some);
        if open && !prev_open.unwrap_or(false) {
            return_focus.set_value(capture_active_html_element());
            if listener.with_value(Option::is_none) {
                listener.set_value(attach_lightbox_keydown(target, dialog_ref, close_lightbox));
            }
            request_animation_frame(move || {
                if let Some(button) = close_btn_ref.try_get_untracked().flatten() {
                    let html_el: &HtmlElement = button.as_ref();
                    focus_html_element(html_el);
                } else if let Some(dialog) = dialog_ref.try_get_untracked().flatten() {
                    let html_el: &HtmlElement = dialog.as_ref();
                    focus_html_element(html_el);
                }
            });
        } else if !open {
            listener.set_value(None);
        }
        open
    });
    on_cleanup(move || {
        sync_open.stop();
        listener.set_value(None);
        drop(return_focus.try_update_value(Option::take));
    });

    view! {
        <Show when=move || target.with(Option::is_some)>
            {move || {
                target.get().map(|item| {
                    let aria_label = item.display_name.clone();
                    let header_name = item.display_name.clone();
                    let dl_name = item.display_name.clone();
                    view! {
                        <div
                            class="fixed inset-0 z-[120] bg-black/75 backdrop-blur-sm flex items-center justify-center p-4 sm:p-8"
                            role="dialog"
                            aria-modal="true"
                            aria-label=aria_label
                            on:click=move |event| {
                                event.stop_propagation();
                                close_lightbox.run(());
                            }
                        >
                            <div
                                node_ref=dialog_ref
                                tabindex="-1"
                                class="max-w-[92vw] max-h-[90vh] flex flex-col rounded-[16px] overflow-hidden bg-surface shadow-[0_24px_64px_rgba(0,0,0,0.45),inset_0_0_0_1px_var(--border-strong)] outline-none"
                                on:click=move |event| event.stop_propagation()
                            >
                                <div class="flex items-center justify-between gap-3 px-4 py-2.5 border-b border-divider bg-surface">
                                    <div class="flex items-center gap-2 min-w-0">
                                        <span class="text-[13px] font-medium text-text-strong truncate">
                                            {header_name}
                                        </span>
                                        <span class="text-[11.5px] text-text-muted tabular-nums whitespace-nowrap flex-none">
                                            {item.size_label}
                                        </span>
                                    </div>
                                    <div class="flex items-center gap-1 flex-none">
                                        <a
                                            href=item.download_url
                                            download=dl_name
                                            aria-label="Download image"
                                            title="Download"
                                            class="h-8 px-2.5 rounded-[8px] inline-flex items-center gap-1.5 text-[12.5px] font-medium text-text hover:bg-hover hover:text-text-strong transition-colors"
                                        >
                                            <IconDownload class="!w-3.5 !h-3.5" />
                                            <span>"Download"</span>
                                        </a>
                                        <button
                                            node_ref=close_btn_ref
                                            type="button"
                                            aria-label="Close preview"
                                            title="Close"
                                            class="w-8 h-8 rounded-[8px] grid place-items-center text-text-muted hover:bg-hover hover:text-text-strong cursor-pointer transition-colors"
                                            on:click=move |_| close_lightbox.run(())
                                        >
                                            <IconClose class="!w-4 !h-4" />
                                        </button>
                                    </div>
                                </div>
                                <div class="overflow-auto flex items-center justify-center bg-canvas/60 p-3">
                                    <img
                                        src=item.inline_url
                                        alt=item.display_name
                                        class="max-w-[86vw] max-h-[76vh] object-contain block rounded-[8px]"
                                    />
                                </div>
                            </div>
                        </div>
                    }
                })
            }}
        </Show>
    }
}

#[component]
pub fn QueuedAttachmentBadges(attachments: Vec<AttachmentBlockDto>) -> impl IntoView {
    view! {
        <div class="flex flex-wrap items-center gap-1 min-w-0">
            {attachments
                .into_iter()
                .map(|att| {
                    let title = format!("{} ({})", att.display_name, format_file_size(att.size_bytes));
                    view! {
                        <span
                            class="inline-flex items-center gap-1 max-w-[160px] h-5 px-1.5 rounded-[5px] bg-surface shadow-[inset_0_0_0_1px_var(--border)] text-[11px] text-text-muted"
                            title=title
                        >
                            <IconPaperclip class="!w-3 !h-3 flex-none" />
                            <span class="truncate">{att.display_name}</span>
                        </span>
                    }
                })
                .collect_view()}
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn columns_count(columns: BentoColumns) -> usize {
        match columns {
            BentoColumns::One => 1,
            BentoColumns::Two => 2,
            BentoColumns::Six => 6,
        }
    }

    fn simulate_css_grid_rows(layout: BentoLayout, count: usize) -> Vec<Vec<bool>> {
        let cols = columns_count(layout.columns);
        let mut grid: Vec<Vec<bool>> = Vec::new();
        for index in 0..count {
            let tile = layout.tile(index);
            assert!(tile.col_span >= 1 && tile.col_span <= cols);
            assert!(tile.row_span >= 1);

            let mut placed = false;
            let mut row = 0;
            while !placed {
                while grid.len() < row + tile.row_span {
                    grid.push(vec![false; cols]);
                }
                for col in 0..=cols - tile.col_span {
                    let fits = (row..row + tile.row_span)
                        .all(|r| (col..col + tile.col_span).all(|c| !grid[r][c]));
                    if fits {
                        for grid_row in grid.iter_mut().skip(row).take(tile.row_span) {
                            for cell in grid_row.iter_mut().skip(col).take(tile.col_span) {
                                *cell = true;
                            }
                        }
                        placed = true;
                        break;
                    }
                }
                row += 1;
            }
        }
        grid
    }

    #[test]
    fn bento_layout_fills_every_row_without_orphan_gaps_for_1_through_12() {
        for count in 1..=12 {
            let layout = BentoLayout::for_count(count);
            let cols = columns_count(layout.columns);
            let grid_class = layout.grid_class();

            assert!(
                grid_class
                    .split_whitespace()
                    .any(|tok| tok == format!("grid-cols-{cols}")),
                "count={count} grid_class={grid_class:?} missing grid-cols-{cols}"
            );
            assert!(
                !grid_class.split_whitespace().any(|tok| tok == "ml-auto"),
                "count={count} grid_class={grid_class:?} should not contain ml-auto"
            );

            for index in 0..count {
                let tile = layout.tile(index);
                let tile_class = tile.class();
                if tile.col_span > 1 {
                    let expected = format!("col-span-{}", tile.col_span);
                    assert!(
                        tile_class.split_whitespace().any(|tok| tok == expected),
                        "count={count} index={index} class={tile_class:?} missing {expected}"
                    );
                }
                if tile.row_span > 1 {
                    let expected = format!("row-span-{}", tile.row_span);
                    assert!(
                        tile_class.split_whitespace().any(|tok| tok == expected),
                        "count={count} index={index} class={tile_class:?} missing {expected}"
                    );
                }
            }

            let rows = simulate_css_grid_rows(layout, count);
            assert!(!rows.is_empty(), "count={count} produced no rows");
            for (row_idx, row) in rows.iter().enumerate() {
                let filled = row.iter().filter(|occupied| **occupied).count();
                assert_eq!(
                    filled, cols,
                    "count={count} row={row_idx} has orphan gap: {filled}/{cols} filled"
                );
            }
        }
    }
}
