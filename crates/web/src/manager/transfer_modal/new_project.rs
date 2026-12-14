// SPDX-License-Identifier: AGPL-3.0-only

use leptos::prelude::*;

use super::a11y::{handle_radiogroup_keydown, radio_tabindex};
use crate::icons::{IconDownload, IconFolder, IconGitBranch};
use crate::project_create_fields::{
    CreateSourceMode, ProjectCreateDraft, project_field_class, project_mono_field_class,
};
use crate::styles::{SEGMENT_GROUP, SEGMENT_OPTION};

#[component]
pub(super) fn NewProjectSection(
    draft: RwSignal<ProjectCreateDraft>,
    submitting: RwSignal<bool>,
    form_error: RwSignal<Option<String>>,
) -> impl IntoView {
    view! {
        <div class="flex flex-col gap-3 rounded-[11px] bg-well/60 shadow-[inset_0_0_0_1px_var(--border)] p-3">
            <div class=SEGMENT_GROUP role="radiogroup" aria-label="New project source">
                {CreateSourceMode::ALL
                    .into_iter()
                    .enumerate()
                    .map(|(idx, source)| {
                        let icon = match source {
                            CreateSourceMode::NewGit => {
                                view! { <IconGitBranch class="!w-3.5 !h-3.5" /> }.into_any()
                            }
                            CreateSourceMode::CloneGit => {
                                view! { <IconDownload class="!w-3.5 !h-3.5" /> }.into_any()
                            }
                            CreateSourceMode::Local => {
                                view! { <IconFolder class="!w-3.5 !h-3.5" /> }.into_any()
                            }
                        };
                        let is_selected = move || draft.with(|d| d.source_mode == source);
                        view! {
                            <button
                                type="button"
                                role="radio"
                                tabindex=move || radio_tabindex(is_selected())
                                aria-checked=move || if is_selected() { "true" } else { "false" }
                                disabled=move || submitting.get()
                                class=format!("{SEGMENT_OPTION} inline-flex items-center justify-center gap-1.5 px-1.5")
                                on:click=move |_| {
                                    form_error.set(None);
                                    draft.update(|d| d.source_mode = source);
                                }
                                on:keydown=move |event| {
                                    handle_radiogroup_keydown(
                                        &event,
                                        &CreateSourceMode::ALL,
                                        idx,
                                        |_| !submitting.get_untracked(),
                                        |next| {
                                            form_error.set(None);
                                            draft.update(|d| d.source_mode = next);
                                        },
                                    );
                                }
                            >
                                {icon}
                                <span class="truncate">{source.label()}</span>
                            </button>
                        }
                    })
                    .collect_view()}
            </div>

            {move || match draft.with(|d| d.source_mode) {
                CreateSourceMode::NewGit => {
                    view! { <NewGitFields draft=draft submitting=submitting form_error=form_error /> }
                        .into_any()
                }
                CreateSourceMode::CloneGit => {
                    view! { <CloneGitFields draft=draft submitting=submitting form_error=form_error /> }
                        .into_any()
                }
                CreateSourceMode::Local => {
                    view! { <LocalDirFields draft=draft submitting=submitting form_error=form_error /> }
                        .into_any()
                }
            }}
        </div>
    }
}

#[component]
fn NewGitFields(
    draft: RwSignal<ProjectCreateDraft>,
    submitting: RwSignal<bool>,
    form_error: RwSignal<Option<String>>,
) -> impl IntoView {
    let field_cls = project_field_class();
    let mono_cls = project_mono_field_class();
    view! {
        <div class="grid grid-cols-[minmax(0,1fr)_136px] max-sm:grid-cols-1 gap-2.5">
            <div class="flex flex-col gap-1 min-w-0">
                <label for="transfer-new-git-name" class="text-[12px] font-medium text-text-muted">
                    "Project name"
                </label>
                <input
                    id="transfer-new-git-name"
                    type="text"
                    class=field_cls
                    placeholder="e.g. ledger-sync"
                    autocomplete="off"
                    spellcheck="false"
                    prop:value=move || draft.with(|d| d.git_name.clone())
                    disabled=move || submitting.get()
                    on:input=move |event| {
                        let value = event_target_value(&event);
                        form_error.set(None);
                        draft.update(|d| d.git_name = value);
                    }
                />
            </div>
            <div class="flex flex-col gap-1 min-w-0">
                <label for="transfer-new-git-branch" class="text-[12px] font-medium text-text-muted">
                    "Default branch"
                </label>
                <input
                    id="transfer-new-git-branch"
                    type="text"
                    class=mono_cls
                    placeholder="main"
                    autocomplete="off"
                    spellcheck="false"
                    prop:value=move || draft.with(|d| d.default_branch.clone())
                    disabled=move || submitting.get()
                    on:input=move |event| {
                        let value = event_target_value(&event);
                        form_error.set(None);
                        draft.update(|d| d.default_branch = value);
                    }
                />
            </div>
        </div>
    }
}

#[component]
fn CloneGitFields(
    draft: RwSignal<ProjectCreateDraft>,
    submitting: RwSignal<bool>,
    form_error: RwSignal<Option<String>>,
) -> impl IntoView {
    let field_cls = project_field_class();
    let mono_cls = project_mono_field_class();
    view! {
        <div class="flex flex-col gap-2.5">
            <div class="flex flex-col gap-1 min-w-0">
                <label for="transfer-clone-url" class="text-[12px] font-medium text-text-muted">
                    "Git URL"
                </label>
                <input
                    id="transfer-clone-url"
                    type="text"
                    class=mono_cls
                    placeholder="git@example.com:org/repo.git or https://…"
                    autocomplete="off"
                    spellcheck="false"
                    prop:value=move || draft.with(|d| d.clone_url.clone())
                    disabled=move || submitting.get()
                    on:input=move |event| {
                        let url = event_target_value(&event);
                        form_error.set(None);
                        draft.update(|d| d.set_clone_url(url));
                    }
                />
            </div>
            <div class="flex flex-col gap-1 min-w-0">
                <label for="transfer-clone-name" class="text-[12px] font-medium text-text-muted">
                    "Project name"
                </label>
                <input
                    id="transfer-clone-name"
                    type="text"
                    class=field_cls
                    placeholder="e.g. ledger-sync"
                    autocomplete="off"
                    spellcheck="false"
                    prop:value=move || draft.with(|d| d.clone_name.clone())
                    disabled=move || submitting.get()
                    on:input=move |event| {
                        let value = event_target_value(&event);
                        form_error.set(None);
                        draft.update(|d| d.set_clone_name(value));
                    }
                />
            </div>
        </div>
    }
}

#[component]
fn LocalDirFields(
    draft: RwSignal<ProjectCreateDraft>,
    submitting: RwSignal<bool>,
    form_error: RwSignal<Option<String>>,
) -> impl IntoView {
    let field_cls = project_field_class();
    let mono_cls = project_mono_field_class();
    view! {
        <div class="flex flex-col gap-2.5">
            <div class="flex flex-col gap-1 min-w-0">
                <label for="transfer-local-name" class="text-[12px] font-medium text-text-muted">
                    "Project name"
                </label>
                <input
                    id="transfer-local-name"
                    type="text"
                    class=field_cls
                    placeholder="e.g. ledger-sync"
                    autocomplete="off"
                    spellcheck="false"
                    prop:value=move || draft.with(|d| d.local_name.clone())
                    disabled=move || submitting.get()
                    on:input=move |event| {
                        let value = event_target_value(&event);
                        form_error.set(None);
                        draft.update(|d| d.local_name = value);
                    }
                />
            </div>
            <div class="flex flex-col gap-1 min-w-0">
                <label for="transfer-local-path" class="text-[12px] font-medium text-text-muted">
                    "Local directory"
                </label>
                <input
                    id="transfer-local-path"
                    type="text"
                    class=mono_cls
                    placeholder="/home/user/projects/app"
                    autocomplete="off"
                    spellcheck="false"
                    prop:value=move || draft.with(|d| d.local_path.clone())
                    disabled=move || submitting.get()
                    on:input=move |event| {
                        let value = event_target_value(&event);
                        form_error.set(None);
                        draft.update(|d| d.local_path = value);
                    }
                />
            </div>
        </div>
    }
}
