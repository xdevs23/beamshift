// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{ProjectRecord, UpdateProjectRequest};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use super::{BrowserState, DeleteConfirmState, DialogBodyKind, ProjectDeleteControls};
use crate::access::AccessCtx;
use crate::api;
use crate::icons::{IconDownload, IconFolder, IconGitBranch};
use crate::project_create_fields::{
    CreateSourceMode, ProjectCreateDraft, project_field_class, project_mono_field_class,
};
use crate::project_display::remote_repo_slug;
use crate::spinner::Spinner;
use crate::styles::{BTN, BTN_PRIMARY, SEGMENT_GROUP, SEGMENT_OPTION};

#[component]
pub(super) fn SourceModeTabs(st: BrowserState) -> impl IntoView {
    let access = use_context::<AccessCtx>();
    let can_fs_browse = Memo::new(move |_| access.is_some_and(AccessCtx::can_host_fs_browse));

    view! {
        <div class="flex-none px-5 pb-3.5 max-sm:px-3 max-sm:pb-2.5">
            <div class=SEGMENT_GROUP role="radiogroup" aria-label="Project source">
                {CreateSourceMode::ALL
                    .into_iter()
                    .map(|mode| {
                        let expected_body = match mode {
                            CreateSourceMode::NewGit => DialogBodyKind::NewGit,
                            CreateSourceMode::CloneGit => DialogBodyKind::CloneGit,
                            CreateSourceMode::Local => DialogBodyKind::LocalBrowser,
                        };
                        let is_selected = move || st.body_kind.get() == expected_body;
                        view! {
                            <Show when=move || mode != CreateSourceMode::Local || can_fs_browse.get()>
                                <button
                                    type="button"
                                    role="radio"
                                    aria-checked=move || if is_selected() { "true" } else { "false" }
                                    disabled=move || st.submitting.get()
                                    class=format!("{SEGMENT_OPTION} inline-flex items-center justify-center gap-1.5 max-sm:gap-1 px-2 max-sm:px-1.5")
                                    on:click=move |_| {
                                        st.form_error.set(None);
                                        st.git.update(|draft| draft.source_mode = mode);
                                    }
                                >
                                    {match mode {
                                        CreateSourceMode::NewGit => {
                                            view! { <IconGitBranch class="!w-3.5 !h-3.5" /> }.into_any()
                                        }
                                        CreateSourceMode::CloneGit => {
                                            view! { <IconDownload class="!w-3.5 !h-3.5" /> }.into_any()
                                        }
                                        CreateSourceMode::Local => {
                                            view! { <IconFolder class="!w-3.5 !h-3.5" /> }.into_any()
                                        }
                                    }}
                                    <span class="truncate">{mode.label()}</span>
                                </button>
                            </Show>
                        }
                    })
                    .collect_view()}
            </div>
        </div>
    }
}

#[component]
pub(super) fn NewGitProjectForm(
    st: BrowserState,
    on_close: Callback<()>,
    on_project_created: Callback<ProjectRecord>,
    on_toast: Callback<(String, bool)>,
) -> impl IntoView {
    let field_cls = project_field_class();
    let mono_field_cls = project_mono_field_class();

    view! {
        <form
            class="flex flex-col flex-1 min-h-0"
            on:submit=move |event| {
                event.prevent_default();
                submit_new_git(st, on_close, on_project_created, on_toast);
            }
        >
            <div class="px-5 pt-0.5 pb-4 max-sm:px-3 max-sm:pb-3 flex flex-col gap-3.5 overflow-y-auto flex-1 min-h-0">
                <div class="grid grid-cols-[minmax(0,1fr)_156px] max-sm:grid-cols-1 gap-3">
                    <div class="flex flex-col gap-[5px] min-w-0">
                        <label for="new-git-name" class="text-[12.5px] font-medium text-text-muted">
                            "Project name"
                        </label>
                        <input
                            id="new-git-name"
                            type="text"
                            class=field_cls
                            placeholder="e.g. ledger-sync"
                            autocomplete="off"
                            spellcheck="false"
                            prop:value=move || st.git.with(|draft| draft.git_name.clone())
                            aria-invalid=move || if st.form_error.get().is_some() { "true" } else { "false" }
                            disabled=move || st.submitting.get()
                            on:input=move |event| {
                                let value = event_target_value(&event);
                                st.form_error.set(None);
                                st.git.update(|draft| draft.git_name = value);
                            }
                        />
                    </div>
                    <div class="flex flex-col gap-[5px] min-w-0">
                        <label for="new-git-branch" class="text-[12.5px] font-medium text-text-muted">
                            "Default branch"
                        </label>
                        <input
                            id="new-git-branch"
                            type="text"
                            class=mono_field_cls
                            placeholder="main"
                            autocomplete="off"
                            spellcheck="false"
                            prop:value=move || st.git.with(|draft| draft.default_branch.clone())
                            disabled=move || st.submitting.get()
                            on:input=move |event| {
                                let value = event_target_value(&event);
                                st.form_error.set(None);
                                st.git.update(|draft| draft.default_branch = value);
                            }
                        />
                    </div>
                </div>

                <div class="flex items-center gap-2.5 px-3 py-2.5 rounded-lg bg-well shadow-[inset_0_0_0_1px_var(--border)] min-w-0">
                    <span class="text-text-muted grid place-items-center flex-none" aria-hidden="true">
                        <IconGitBranch class="!w-[15px] !h-[15px]" />
                    </span>
                    <div class="flex-1 min-w-0 flex flex-col gap-px">
                        <span class="text-[11.5px] font-semibold text-text-faint">"Managed repository"</span>
                        <span class="text-xs text-text truncate">"Server-managed Git repo · starts on the default branch"</span>
                    </div>
                    <span class="flex-none px-2 py-0.5 rounded-[5px] bg-hover shadow-[inset_0_0_0_1px_var(--border)] text-[11px] font-medium text-text-muted whitespace-nowrap">
                        "Managed Git"
                    </span>
                </div>

                <FormErrorBanner st=st />
            </div>

            <footer class="flex-none flex items-center justify-end gap-2 px-5 pt-3 pb-4 max-sm:px-3 max-sm:py-3 max-sm:flex-wrap shadow-[inset_0_1px_0_0_var(--border)]">
                <span class="mr-auto text-xs text-text-faint max-sm:w-full max-sm:mr-0 max-sm:mb-0.5">
                    "Starts on the default branch · add worktrees for parallel sessions"
                </span>
                <button
                    type="button"
                    class=format!("{BTN} max-sm:min-h-11 max-sm:flex-1")
                    disabled=move || st.submitting.get()
                    on:click=move |_| on_close.run(())
                >
                    "Cancel"
                </button>
                <button
                    type="submit"
                    class=format!("{BTN_PRIMARY} max-sm:min-h-11 max-sm:flex-1")
                    disabled=move || {
                        st.submitting.get() || st.git.with(|draft| !draft.is_new_git_valid())
                    }
                >
                    {move || if st.submitting.get() { "Creating…" } else { "Create project" }}
                </button>
            </footer>
        </form>
    }
}

#[component]
pub(super) fn CloneGitProjectForm(
    st: BrowserState,
    on_close: Callback<()>,
    on_project_created: Callback<ProjectRecord>,
    on_toast: Callback<(String, bool)>,
) -> impl IntoView {
    let field_cls = project_field_class();
    let mono_field_cls = project_mono_field_class();

    let name_hint = move || {
        st.git.with(|draft| {
            if draft.clone_name_touched {
                "Custom name"
            } else if !draft.clone_name.trim().is_empty() {
                "Derived from URL"
            } else {
                "Auto-filled from URL"
            }
        })
    };

    view! {
        <form
            class="flex flex-col flex-1 min-h-0"
            on:submit=move |event| {
                event.prevent_default();
                submit_clone_git(st, on_close, on_project_created, on_toast);
            }
        >
            <div class="px-5 pt-0.5 pb-4 max-sm:px-3 max-sm:pb-3 flex flex-col gap-3.5 overflow-y-auto flex-1 min-h-0">
                <div class="flex flex-col gap-[5px] min-w-0">
                    <label for="clone-git-url" class="text-[12.5px] font-medium text-text-muted">
                        "Git URL"
                    </label>
                    <input
                        id="clone-git-url"
                        type="text"
                        class=mono_field_cls
                        placeholder="git@github.com:org/repo.git or https://…"
                        autocomplete="off"
                        spellcheck="false"
                        prop:value=move || st.git.with(|draft| draft.clone_url.clone())
                        aria-invalid=move || if st.form_error.get().is_some() { "true" } else { "false" }
                        disabled=move || st.submitting.get()
                        on:input=move |event| {
                            let url = event_target_value(&event);
                            st.form_error.set(None);
                            st.git.update(|draft| draft.set_clone_url(url));
                        }
                    />
                </div>

                <div class="flex flex-col gap-[5px] min-w-0">
                    <div class="flex items-baseline justify-between gap-2">
                        <label for="clone-git-name" class="text-[12.5px] font-medium text-text-muted">
                            "Project name"
                        </label>
                        <span class="text-[11.5px] text-text-faint">{name_hint}</span>
                    </div>
                    <input
                        id="clone-git-name"
                        type="text"
                        class=field_cls
                        placeholder="e.g. voidport-protocol"
                        autocomplete="off"
                        spellcheck="false"
                        prop:value=move || st.git.with(|draft| draft.clone_name.clone())
                        disabled=move || st.submitting.get()
                        on:input=move |event| {
                            let value = event_target_value(&event);
                            st.form_error.set(None);
                            st.git.update(|draft| draft.set_clone_name(value));
                        }
                    />
                </div>

                <CloneInfoWell st=st />
                <FormErrorBanner st=st />
            </div>

            <CloneGitFooter st=st on_close=on_close />
        </form>
    }
}

#[component]
fn CloneGitFooter(st: BrowserState, on_close: Callback<()>) -> impl IntoView {
    view! {
        <footer class="flex-none flex items-center justify-end gap-2 px-5 pt-3 pb-4 max-sm:px-3 max-sm:py-3 max-sm:flex-wrap shadow-[inset_0_1px_0_0_var(--border)]">
            <span class="mr-auto text-xs text-text-faint max-sm:w-full max-sm:mr-0 max-sm:mb-0.5">
                "SSH and HTTPS remotes supported"
            </span>
            <button
                type="button"
                class=format!("{BTN} max-sm:min-h-11 max-sm:flex-1")
                disabled=move || st.submitting.get()
                on:click=move |_| on_close.run(())
            >
                "Cancel"
            </button>
            <button
                type="submit"
                class=format!("{BTN_PRIMARY} max-sm:min-h-11 max-sm:flex-1")
                disabled=move || {
                    st.submitting.get() || st.git.with(|draft| !draft.is_clone_git_valid())
                }
            >
                <Show when=move || st.submitting.get()>
                    <Spinner class="!w-3.5 !h-3.5" />
                </Show>
                <span>{move || if st.submitting.get() { "Cloning…" } else { "Clone project" }}</span>
            </button>
        </footer>
    }
}

#[component]
fn CloneInfoWell(st: BrowserState) -> impl IntoView {
    view! {
        <div class="flex items-center gap-2.5 px-3 py-2.5 rounded-lg bg-well shadow-[inset_0_0_0_1px_var(--border)] min-w-0">
            <span class="text-text-muted grid place-items-center flex-none" aria-hidden="true">
                <IconDownload class="!w-[15px] !h-[15px]" />
            </span>
            <div class="flex-1 min-w-0 flex flex-col gap-px">
                <span class="text-[11.5px] font-semibold text-text-faint">"Managed clone"</span>
                <span class="text-xs text-text truncate">
                    {move || {
                        st.git.with(|draft| {
                            remote_repo_slug(&draft.clone_url).map_or_else(
                                || String::from("Cloned into server-managed Git repo"),
                                |slug| format!("Remote: {slug}"),
                            )
                        })
                    }}
                </span>
            </div>
            <span class="flex-none px-2 py-0.5 rounded-[5px] bg-hover shadow-[inset_0_0_0_1px_var(--border)] text-[11px] font-medium text-text-muted whitespace-nowrap">
                "Bare clone"
            </span>
        </div>
    }
}

#[component]
pub(super) fn EditManagedGitForm(
    st: BrowserState,
    on_close: Callback<()>,
    on_delete: Callback<bool>,
    on_toast: Callback<(String, bool)>,
) -> impl IntoView {
    let field_cls = project_field_class();
    let remote_label = move || {
        st.editing_project.with(|project| {
            project
                .as_ref()
                .and_then(|record| record.remote_url.as_deref())
                .and_then(remote_repo_slug)
                .unwrap_or_else(|| String::from("Server-managed bare Git repository"))
        })
    };
    let remote_title = move || {
        st.editing_project.with(|project| {
            project
                .as_ref()
                .and_then(|record| record.remote_url.as_deref())
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .map_or_else(|| String::from("Managed Git repository"), str::to_owned)
        })
    };

    view! {
        <form
            class="flex flex-col flex-1 min-h-0"
            on:submit=move |event| {
                event.prevent_default();
                if let Some(project_id) = st.url_state.with_untracked(|state| state.edit_project.clone()) {
                    submit_edit_managed_git(st, project_id, on_close, on_toast);
                }
            }
        >
            <div class="px-5 pt-0.5 pb-4 max-sm:px-3 max-sm:pb-3 flex flex-col gap-3.5 overflow-y-auto flex-1 min-h-0">
                <div class="flex flex-col gap-[5px] min-w-0">
                    <label for="edit-managed-git-name" class="text-[12.5px] font-medium text-text-muted">
                        "Project name"
                    </label>
                    <input
                        id="edit-managed-git-name"
                        type="text"
                        class=field_cls
                        placeholder="e.g. ledger-sync"
                        autocomplete="off"
                        spellcheck="false"
                        prop:value=move || st.name_input.get()
                        aria-invalid=move || if st.form_error.get().is_some() { "true" } else { "false" }
                        disabled=move || st.submitting.get()
                        on:input=move |event| {
                            st.name_touched.set(true);
                            st.form_error.set(None);
                            st.name_input.set(event_target_value(&event));
                        }
                    />
                </div>

                <div
                    class="flex items-center gap-2.5 px-3 py-2.5 rounded-lg bg-well shadow-[inset_0_0_0_1px_var(--border)] min-w-0"
                    title=remote_title
                >
                    <span class="text-text-muted grid place-items-center flex-none" aria-hidden="true">
                        <IconGitBranch class="!w-[15px] !h-[15px]" />
                    </span>
                    <div class="flex-1 min-w-0 flex flex-col gap-px">
                        <span class="text-[11.5px] font-semibold text-text-faint">"Managed Git repository"</span>
                        <span class="font-mono text-xs text-text truncate">{remote_label}</span>
                    </div>
                    <span class="flex-none px-2 py-0.5 rounded-[5px] bg-hover shadow-[inset_0_0_0_1px_var(--border)] text-[11px] font-medium text-text-muted whitespace-nowrap">
                        "Managed Git"
                    </span>
                </div>

                <Show when=move || st.delete_confirm.get() != DeleteConfirmState::Idle>
                    <p
                        class="px-3 py-2.5 rounded-lg bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] text-[12.5px] leading-relaxed"
                        role="alert"
                    >
                        "Deletes the managed Git repo and all worktrees on disk, including uncommitted changes."
                    </p>
                </Show>

                <FormErrorBanner st=st />
            </div>

            <footer class="flex-none flex items-center justify-end gap-2 px-5 pt-3 pb-4 max-sm:px-3 max-sm:py-3 max-sm:flex-wrap shadow-[inset_0_1px_0_0_var(--border)]">
                <div class="mr-auto max-sm:w-full max-sm:mr-0 max-sm:mb-1 flex items-center">
                    <ProjectDeleteControls st=st on_delete=on_delete />
                </div>
                <button
                    type="button"
                    class=format!("{BTN} max-sm:min-h-11 max-sm:flex-1")
                    disabled=move || st.submitting.get()
                    on:click=move |_| on_close.run(())
                >
                    "Cancel"
                </button>
                <button
                    type="submit"
                    class=format!("{BTN_PRIMARY} max-sm:min-h-11 max-sm:flex-1")
                    disabled=move || st.submitting.get() || st.name_input.get().trim().is_empty()
                >
                    {move || if st.submitting.get() { "Saving…" } else { "Save changes" }}
                </button>
            </footer>
        </form>
    }
}

#[component]
fn FormErrorBanner(st: BrowserState) -> impl IntoView {
    view! {
        <Show when=move || st.form_error.get().is_some()>
            <p class="text-[12.5px] text-danger-text w-full" role="alert">
                {move || st.form_error.get().unwrap_or_default()}
            </p>
        </Show>
    }
}

fn submit_new_git(
    st: BrowserState,
    on_close: Callback<()>,
    on_project_created: Callback<ProjectRecord>,
    on_toast: Callback<(String, bool)>,
) {
    if st.submitting.get_untracked() {
        return;
    }
    let request = match st
        .git
        .with_untracked(ProjectCreateDraft::build_new_git_request)
    {
        Ok(req) => req,
        Err(message) => {
            st.form_error.set(Some(String::from(message)));
            return;
        }
    };
    let attempt_id = st.begin_submit();
    spawn_local(async move {
        let result = api::create_project(&request).await;
        if !st.is_current_submit(attempt_id) {
            return;
        }
        st.submitting.set(false);
        match result {
            Ok(created) => {
                let message = format!("Created {}", created.name);
                on_close.run(());
                on_project_created.run(created);
                on_toast.run((message, false));
            }
            Err(err) => st.form_error.set(Some(err.to_string())),
        }
    });
}

fn submit_clone_git(
    st: BrowserState,
    on_close: Callback<()>,
    on_project_created: Callback<ProjectRecord>,
    on_toast: Callback<(String, bool)>,
) {
    if st.submitting.get_untracked() {
        return;
    }
    let request = match st
        .git
        .with_untracked(ProjectCreateDraft::build_clone_git_request)
    {
        Ok(req) => req,
        Err(message) => {
            st.form_error.set(Some(String::from(message)));
            return;
        }
    };
    let attempt_id = st.begin_submit();
    spawn_local(async move {
        let result = api::create_project(&request).await;
        if !st.is_current_submit(attempt_id) {
            return;
        }
        st.submitting.set(false);
        match result {
            Ok(created) => {
                let message = format!("Cloned {}", created.name);
                on_close.run(());
                on_project_created.run(created);
                on_toast.run((message, false));
            }
            Err(err) => st.form_error.set(Some(err.to_string())),
        }
    });
}

fn submit_edit_managed_git(
    st: BrowserState,
    project_id: String,
    on_close: Callback<()>,
    on_toast: Callback<(String, bool)>,
) {
    if st.submitting.get_untracked() {
        return;
    }
    let name = st.name_input.get_untracked().trim().to_owned();
    if name.is_empty() {
        st.form_error
            .set(Some(String::from("Enter a project name.")));
        return;
    }
    let attempt_id = st.begin_submit();
    spawn_local(async move {
        let result = api::update_project(
            &project_id,
            &UpdateProjectRequest {
                name: name.clone(),
                root_path: None,
            },
        )
        .await;
        if !st.is_current_submit(attempt_id) {
            return;
        }
        st.submitting.set(false);
        match result {
            Ok(()) => {
                on_close.run(());
                on_toast.run((format!("Saved {name}"), false));
            }
            Err(err) => st.form_error.set(Some(err.to_string())),
        }
    });
}
