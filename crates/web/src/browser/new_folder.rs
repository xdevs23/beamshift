// SPDX-License-Identifier: AGPL-3.0-only

use leptos::attr::custom::custom_attribute;
use leptos::html;
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use super::{BrowserState, COARSE_TOUCH_TARGET, NAV_BTN};
use crate::api;
use crate::board_draft_modal::focus_element;
use crate::icons::IconClose;
use crate::styles::BTN;

#[derive(Clone, Default)]
pub(super) struct NewFolderForm {
    draft: Option<NewFolderDraft>,
    requests_sent: u64,
}

#[derive(Clone, Default)]
struct NewFolderDraft {
    name: String,
    pending_request: Option<u64>,
}

impl NewFolderForm {
    pub(super) fn is_open(&self) -> bool {
        self.draft.is_some()
    }

    pub(super) fn is_creating(&self) -> bool {
        self.draft
            .as_ref()
            .is_some_and(|draft| draft.pending_request.is_some())
    }

    fn can_submit(&self) -> bool {
        self.draft
            .as_ref()
            .is_some_and(|draft| draft.pending_request.is_none() && !draft.name.trim().is_empty())
    }

    fn draft_name(&self) -> String {
        self.draft
            .as_ref()
            .map(|draft| draft.name.clone())
            .unwrap_or_default()
    }

    pub(super) fn toggle(&mut self) {
        self.draft = match self.draft.take() {
            Some(_) => None,
            None => Some(NewFolderDraft::default()),
        };
    }

    pub(super) fn discard(&mut self) {
        self.draft = None;
    }

    fn set_name(&mut self, name: String) {
        if let Some(draft) = self.draft.as_mut() {
            draft.name = name;
        }
    }

    fn begin_request(&mut self) -> Option<(u64, String)> {
        if !self.can_submit() {
            return None;
        }
        let draft = self.draft.as_mut()?;
        self.requests_sent = self.requests_sent.wrapping_add(1);
        draft.pending_request = Some(self.requests_sent);
        Some((self.requests_sent, draft.name.trim().to_owned()))
    }

    fn finish_request(&mut self, request: u64, created: bool) -> bool {
        let Some(draft) = self.draft.as_mut() else {
            return false;
        };
        if draft.pending_request != Some(request) {
            return false;
        }
        if created {
            self.draft = None;
        } else {
            draft.pending_request = None;
        }
        true
    }
}

#[component]
pub(super) fn NewFolderRow(st: BrowserState, on_navigate: Callback<String>) -> impl IntoView {
    let input_ref = NodeRef::<html::Input>::new();
    input_ref.on_load(|input| focus_element(&input));
    let creating = move || st.new_folder.with(NewFolderForm::is_creating);

    view! {
        <form
            class="flex items-center gap-1.5 px-1.5 pt-1.5 min-w-0"
            on:submit=move |event| {
                event.prevent_default();
                submit_new_folder(st, on_navigate);
            }
        >
            <input
                node_ref=input_ref
                type="text"
                class="flex-1 min-w-0 h-9 [@media(pointer:coarse)]:min-h-[44px] px-2.5 rounded-[7px] border-0 bg-field text-[13px] max-sm:text-[16px] shadow-[inset_0_0_0_1px_var(--focus)]"
                placeholder="New folder name"
                aria-label="New folder name"
                autocapitalize="off"
                {..custom_attribute("autocorrect", "off")}
                spellcheck="false"
                autocomplete="off"
                enterkeyhint="done"
                readonly=creating
                prop:value=move || st.new_folder.with(NewFolderForm::draft_name)
                on:input=move |event| {
                    let name = event_target_value(&event);
                    st.new_folder.update(|form| form.set_name(name));
                }
                on:keydown=move |event| {
                    if event.key() == "Escape" {
                        event.stop_propagation();
                        if !st.new_folder.with_untracked(NewFolderForm::is_creating) {
                            st.discard_new_folder_draft();
                        }
                    }
                }
            />
            <button
                type="submit"
                class=format!("{BTN} !min-h-[34px] [@media(pointer:coarse)]:!min-h-[44px] !px-3")
                disabled=move || !st.new_folder.with(NewFolderForm::can_submit)
            >
                {move || if creating() { "Creating…" } else { "Create" }}
            </button>
            <button
                type="button"
                class=format!("{NAV_BTN} {COARSE_TOUCH_TARGET}")
                aria-label="Cancel new folder"
                disabled=creating
                on:click=move |_| st.discard_new_folder_draft()
            >
                <IconClose />
            </button>
        </form>
    }
}

fn submit_new_folder(st: BrowserState, on_navigate: Callback<String>) {
    let Some(parent) = st
        .listing
        .with_untracked(|listing| listing.as_ref().map(|data| data.current_path.clone()))
    else {
        return;
    };
    let Some((request, name)) = st
        .new_folder
        .try_update(NewFolderForm::begin_request)
        .flatten()
    else {
        return;
    };
    st.browse_error.set(None);

    spawn_local(async move {
        let result = api::create_fs_directory(&parent, &name).await;
        let is_current = st
            .new_folder
            .try_update(|form| form.finish_request(request, result.is_ok()))
            .unwrap_or(false);
        if !is_current {
            return;
        }
        match result {
            Ok(created) => on_navigate.run(created.path),
            Err(err) => st.browse_error.set(Some(err.to_string())),
        }
    });
}
