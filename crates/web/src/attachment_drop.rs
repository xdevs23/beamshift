// SPDX-License-Identifier: AGPL-3.0-only

use leptos::prelude::*;
use wasm_bindgen::JsValue;
use web_sys::{DataTransferItem, DataTransferItemList, DragEvent, File};

use crate::attachments::AttachmentController;
use crate::icons::IconUpload;
use crate::styles::ISLAND;

// https://html.spec.whatwg.org/multipage/dnd.html#dom-datatransfer-types (checked 2026-12-07)
const FILES_DRAG_TYPE: &str = "Files";
// https://html.spec.whatwg.org/multipage/dnd.html#dom-datatransfer-dropeffect (checked 2026-12-07)
const COPY_DROP_EFFECT: &str = "copy";
// https://html.spec.whatwg.org/multipage/dnd.html#dom-datatransferitem-kind (checked 2026-12-07)
const FILE_ITEM_KIND: &str = "file";

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DragDepthCounter {
    depth: u32,
}

impl DragDepthCounter {
    pub const fn enter(&mut self) -> bool {
        self.depth = self.depth.saturating_add(1);
        self.depth > 0
    }

    pub const fn leave(&mut self) -> bool {
        self.depth = self.depth.saturating_sub(1);
        self.depth > 0
    }

    pub const fn reset(&mut self) -> bool {
        let was_active = self.depth > 0;
        self.depth = 0;
        was_active
    }
}

#[derive(Clone, Copy)]
pub struct DragDropState {
    pub active: ReadSignal<bool>,
    set_active: WriteSignal<bool>,
    counter: StoredValue<DragDepthCounter>,
}

impl DragDropState {
    pub fn new() -> Self {
        let (active, set_active) = signal(false);
        Self {
            active,
            set_active,
            counter: StoredValue::new(DragDepthCounter::default()),
        }
    }

    pub fn handle_drag_enter(self, event: &DragEvent) {
        if !carries_files(event) {
            return;
        }
        event.prevent_default();
        let active = self
            .counter
            .try_update_value(DragDepthCounter::enter)
            .unwrap_or(false);
        if active && !self.active.get_untracked() {
            self.set_active.set(true);
        }
    }

    pub fn handle_drag_over(event: &DragEvent) {
        if !carries_files(event) {
            return;
        }
        event.prevent_default();
        if let Some(transfer) = event.data_transfer() {
            transfer.set_drop_effect(COPY_DROP_EFFECT);
        }
    }

    pub fn handle_drag_leave(self, event: &DragEvent) {
        if !carries_files(event) {
            return;
        }
        let active = self
            .counter
            .try_update_value(DragDepthCounter::leave)
            .unwrap_or(false);
        if !active && self.active.get_untracked() {
            self.set_active.set(false);
        }
    }

    pub fn handle_drop(self, event: &DragEvent) -> Option<DroppedItems> {
        if !carries_files(event) {
            return None;
        }
        event.prevent_default();
        self.reset();
        Some(
            event
                .data_transfer()
                .map(|transfer| DroppedItems::read(&transfer.items()))
                .unwrap_or_default(),
        )
    }

    pub fn reset(self) {
        let was_active = self
            .counter
            .try_update_value(DragDepthCounter::reset)
            .unwrap_or(false);
        if was_active || self.active.get_untracked() {
            self.set_active.set(false);
        }
    }
}

#[derive(Clone, Copy)]
pub struct FileDropZone {
    pub active: ReadSignal<bool>,
    drag: DragDropState,
    attachments: AttachmentController,
    tab_id: Memo<Option<String>>,
}

impl FileDropZone {
    pub fn new(attachments: AttachmentController, tab_id: Memo<Option<String>>) -> Self {
        let drag = DragDropState::new();
        Self {
            active: drag.active,
            drag,
            attachments,
            tab_id,
        }
    }

    pub fn handle_drag_enter(self, event: &DragEvent) {
        self.drag.handle_drag_enter(event);
    }

    pub fn handle_drag_over(event: &DragEvent) {
        DragDropState::handle_drag_over(event);
    }

    pub fn handle_drag_leave(self, event: &DragEvent) {
        self.drag.handle_drag_leave(event);
    }

    pub fn handle_drop(self, event: &DragEvent) {
        let Some(dropped) = self.drag.handle_drop(event) else {
            return;
        };
        let Some(tab_id) = self.tab_id.get_untracked() else {
            return;
        };
        if dropped.has_folders {
            self.attachments.report_folders_skipped();
        }
        self.attachments.attach_files(&tab_id, dropped.files);
    }
}

#[derive(Default)]
pub struct DroppedItems {
    pub files: Vec<File>,
    pub has_folders: bool,
}

impl DroppedItems {
    pub fn read(list: &DataTransferItemList) -> Self {
        let mut dropped = Self::default();
        let file_items = (0..list.length())
            .filter_map(|index| list.get(index))
            .filter(|item| item.kind() == FILE_ITEM_KIND);
        for item in file_items {
            if is_folder(&item) {
                dropped.has_folders = true;
            } else if let Some(file) = read_dropped_file(&item) {
                dropped.files.push(file);
            }
        }
        dropped
    }
}

fn is_folder(item: &DataTransferItem) -> bool {
    match item.webkit_get_as_entry() {
        Ok(entry) => entry.is_some_and(|entry| entry.is_directory()),
        Err(cause) => {
            warn_drop_failure("folder check", &cause);
            false
        }
    }
}

fn read_dropped_file(item: &DataTransferItem) -> Option<File> {
    item.get_as_file().unwrap_or_else(|cause| {
        warn_drop_failure("reading a dropped file", &cause);
        None
    })
}

fn warn_drop_failure(step: &'static str, cause: &JsValue) {
    web_sys::console::warn_2(
        &JsValue::from_str(&format!("file drop: {step} failed")),
        cause,
    );
}

pub fn carries_files(event: &DragEvent) -> bool {
    event.data_transfer().is_some_and(|transfer| {
        transfer
            .types()
            .includes(&JsValue::from_str(FILES_DRAG_TYPE), 0)
    })
}

#[component]
pub fn FileDropOverlay(active: ReadSignal<bool>) -> impl IntoView {
    view! {
        <Show when=move || active.get()>
            <div
                class="absolute inset-0 z-30 pointer-events-none p-4 bg-canvas/70 backdrop-blur-sm max-md:p-2.5"
                aria-hidden="true"
            >
                <div class="w-full h-full grid place-items-center rounded-[14px] border-2 border-dashed border-border-strong">
                    <div class=format!("{ISLAND} px-5 py-3.5 inline-flex items-center gap-3 text-[14px] font-medium text-text-strong motion-safe:animate-rise")>
                        <IconUpload />
                        <span>"Drop files to attach"</span>
                    </div>
                </div>
            </div>
        </Show>
    }
}

#[cfg(test)]
mod tests {
    use super::DragDepthCounter;

    #[test]
    fn drag_depth_counter_tracks_nested_enter_leave_and_reset() {
        let mut counter = DragDepthCounter::default();
        assert!(!counter.leave());
        assert!(counter.enter());
        assert!(counter.enter());
        assert!(counter.leave());
        assert!(!counter.leave());
        assert!(!counter.leave());

        assert!(counter.enter());
        assert!(counter.enter());
        assert!(counter.reset());
        assert!(!counter.reset());
    }
}
