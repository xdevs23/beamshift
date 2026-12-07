// SPDX-License-Identifier: AGPL-3.0-only

use leptos::html;
use leptos::prelude::*;
use web_sys::{File, FileList};

use crate::attachments::AttachmentController;
use crate::icons::{IconClose, IconPaperclip};
use crate::styles::{
    COMPANION_DESKTOP_BASE, COMPANION_DESKTOP_BUSY, COMPANION_DESKTOP_IDLE, COMPANION_MOBILE_BASE,
    COMPANION_MOBILE_GLASS, COMPANION_MOTION, ISLAND,
};

const FOCUS_WITHIN_RING: &str = "has-[:focus-visible]:outline-2 has-[:focus-visible]:outline-focus has-[:focus-visible]:outline-offset-2";
const PICKER_BUTTON: &str = "w-full h-full inline-flex items-center justify-center cursor-pointer focus-visible:outline-none";
const DESKTOP_CANCEL: &str = "-mr-1 w-6 h-6 rounded-[6px] inline-flex items-center justify-center text-text-muted hover:bg-hover hover:text-text-strong cursor-pointer focus-visible:outline-none";
const MOBILE_CANCEL: &str = "-mr-2 w-9 h-9 rounded-[9px] inline-flex items-center justify-center text-text-muted hover:bg-hover hover:text-text-strong cursor-pointer focus-visible:outline-none";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Surface {
    Desktop,
    Mobile,
}

impl Surface {
    fn frame_class(self, uploading: bool) -> String {
        let state = match (self, uploading) {
            (Self::Desktop, false) => String::from(COMPANION_DESKTOP_IDLE),
            (Self::Desktop, true) => String::from(COMPANION_DESKTOP_BUSY),
            (Self::Mobile, false) => format!("w-11 {COMPANION_MOBILE_GLASS}"),
            (Self::Mobile, true) => format!("w-auto px-3 {COMPANION_MOBILE_GLASS}"),
        };
        let base = match self {
            Self::Desktop => COMPANION_DESKTOP_BASE,
            Self::Mobile => COMPANION_MOBILE_BASE,
        };
        format!("{base} {state} {COMPANION_MOTION} {FOCUS_WITHIN_RING}")
    }

    const fn cancel_class(self) -> &'static str {
        match self {
            Self::Desktop => DESKTOP_CANCEL,
            Self::Mobile => MOBILE_CANCEL,
        }
    }
}

#[component]
pub fn AttachFilesDesktop(
    attachments: AttachmentController,
    active_tab_id: Memo<Option<String>>,
) -> impl IntoView {
    view! {
        <div class=format!("{ISLAND} p-[5px] flex-none [@media(pointer:coarse)]:hidden")>
            <AttachFilesButton
                attachments=attachments
                active_tab_id=active_tab_id
                surface=Surface::Desktop
            />
        </div>
    }
}

#[component]
pub fn AttachFilesMobile(
    attachments: AttachmentController,
    active_tab_id: Memo<Option<String>>,
) -> impl IntoView {
    view! {
        <AttachFilesButton attachments=attachments active_tab_id=active_tab_id surface=Surface::Mobile />
    }
}

#[component]
fn AttachFilesButton(
    attachments: AttachmentController,
    active_tab_id: Memo<Option<String>>,
    surface: Surface,
) -> impl IntoView {
    let picker_ref = NodeRef::<html::Input>::new();
    let uploading = Memo::new(move |_| attachments.phase.get().is_uploading());
    let percent = Memo::new(move |_| attachments.phase.get().uploaded_percent().unwrap_or(0));

    let attach_picked_files = move || {
        let Some(picker) = picker_ref.get_untracked() else {
            return;
        };
        let files = picker
            .files()
            .map(|list| file_list_items(&list))
            .unwrap_or_default();
        picker.set_value("");
        if let Some(tab_id) = active_tab_id.get_untracked() {
            attachments.attach_files(&tab_id, files);
        }
    };

    view! {
        <input
            node_ref=picker_ref
            type="file"
            multiple
            class="hidden"
            tabindex="-1"
            aria-hidden="true"
            on:change=move |_| attach_picked_files()
        />
        <div class=move || surface.frame_class(uploading.get())>
            <Show
                when=move || uploading.get()
                fallback=move || view! {
                    <button
                        type="button"
                        class=PICKER_BUTTON
                        title="Attach files"
                        aria-label="Attach files"
                        on:mousedown=|event| event.prevent_default()
                        on:click=move |_| {
                            if let Some(picker) = picker_ref.get_untracked() {
                                picker.click();
                            }
                        }
                    >
                        <IconPaperclip />
                    </button>
                }
            >
                <span>"Uploading"</span>
                <span class="tabular-nums min-w-[4ch] text-right">{move || format!("{}%", percent.get())}</span>
                <button
                    type="button"
                    class=surface.cancel_class()
                    title="Cancel upload"
                    aria-label="Cancel upload"
                    on:mousedown=|event| event.prevent_default()
                    on:click=move |_| attachments.cancel()
                >
                    <IconClose class="!w-3.5 !h-3.5" />
                </button>
            </Show>
        </div>
    }
}

pub fn file_list_items(list: &FileList) -> Vec<File> {
    (0..list.length())
        .filter_map(|index| list.get(index))
        .collect()
}
