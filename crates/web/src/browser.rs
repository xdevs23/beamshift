// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    CreateProjectRequest, FsBrowseResponse, FsEntry, FsEntryKind, ProjectRecord,
    UpdateProjectRequest,
};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::access::AccessCtx;
use crate::api;
use crate::icons::{
    IconArrowLeft, IconArrowUp, IconChevronRight, IconClose, IconFile, IconFolder, IconFolderPlus,
    IconGitBranch, IconHome, IconPencil, IconSearch, IconServer,
};
use crate::project_create_fields::{CreateSourceMode, ProjectCreateDraft};
use crate::project_display::is_managed_git;
use crate::styles::{BTN, BTN_DANGER, BTN_DANGER_GHOST, BTN_PRIMARY, GLASS_SHEET, ICON_BTN, RISE};
use crate::url_state::{SheetView, UrlState};

mod git_modes;
mod new_folder;

use git_modes::{CloneGitProjectForm, EditManagedGitForm, NewGitProjectForm, SourceModeTabs};
use new_folder::{NewFolderForm, NewFolderRow};

const NAV_BTN: &str = "w-[34px] h-[34px] flex-none grid place-items-center rounded-md text-text-muted hover:enabled:bg-glass-hover hover:enabled:text-text disabled:opacity-35 transition-colors cursor-pointer disabled:cursor-default";
const COARSE_TOUCH_TARGET: &str = "[@media(pointer:coarse)]:w-11 [@media(pointer:coarse)]:h-11";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DialogBodyKind {
    None,
    NewGit,
    CloneGit,
    LocalBrowser,
    EditManagedGit,
    LoadingProject,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum DeleteConfirmState {
    #[default]
    Idle,
    Confirm,
    ConfirmForce,
}

#[derive(Clone, Copy)]
struct BrowserState {
    url_state: ReadSignal<UrlState>,
    set_url_state: WriteSignal<UrlState>,
    editing_project: Memo<Option<ProjectRecord>>,
    git: RwSignal<ProjectCreateDraft>,
    body_kind: Memo<DialogBodyKind>,
    dir: RwSignal<Option<String>>,
    show_hidden: RwSignal<bool>,
    listing: RwSignal<Option<FsBrowseResponse>>,
    loading: RwSignal<bool>,
    browse_error: RwSignal<Option<String>>,
    submit_seq: RwSignal<u64>,
    history: RwSignal<Vec<String>>,
    filter: RwSignal<String>,
    editing_path: RwSignal<bool>,
    path_input: RwSignal<String>,
    name_input: RwSignal<String>,
    name_touched: RwSignal<bool>,
    form_error: RwSignal<Option<String>>,
    submitting: RwSignal<bool>,
    delete_confirm: RwSignal<DeleteConfirmState>,
    new_folder: RwSignal<NewFolderForm>,
}

impl BrowserState {
    fn new(
        url_state: ReadSignal<UrlState>,
        set_url_state: WriteSignal<UrlState>,
        projects: ReadSignal<Vec<ProjectRecord>>,
        submitting: RwSignal<bool>,
    ) -> Self {
        let editing_project = Memo::new(move |_| {
            let state = url_state.get();
            if state.view != SheetView::EditProject {
                return None;
            }
            let target_id = state.edit_project.as_deref()?;
            projects
                .get()
                .into_iter()
                .find(|project| project.id == target_id)
        });
        let git = RwSignal::new(ProjectCreateDraft::default());
        let source_mode = Memo::new(move |_| git.with(|draft| draft.source_mode));
        let body_kind = Memo::new(move |_| match url_state.with(|state| state.view) {
            SheetView::None => DialogBodyKind::None,
            SheetView::AddProject => match source_mode.get() {
                CreateSourceMode::NewGit => DialogBodyKind::NewGit,
                CreateSourceMode::CloneGit => DialogBodyKind::CloneGit,
                CreateSourceMode::Local => DialogBodyKind::LocalBrowser,
            },
            SheetView::EditProject => editing_project.with(|project| match project {
                Some(record) if is_managed_git(record) => DialogBodyKind::EditManagedGit,
                Some(_) => DialogBodyKind::LocalBrowser,
                None => DialogBodyKind::LoadingProject,
            }),
        });
        Self {
            url_state,
            set_url_state,
            editing_project,
            git,
            body_kind,
            dir: RwSignal::new(None),
            show_hidden: RwSignal::new(false),
            listing: RwSignal::new(None),
            loading: RwSignal::new(false),
            browse_error: RwSignal::new(None),
            submit_seq: RwSignal::new(0),
            history: RwSignal::new(Vec::new()),
            filter: RwSignal::new(String::new()),
            editing_path: RwSignal::new(false),
            path_input: RwSignal::new(String::new()),
            name_input: RwSignal::new(String::new()),
            name_touched: RwSignal::new(false),
            form_error: RwSignal::new(None),
            submitting,
            delete_confirm: RwSignal::new(DeleteConfirmState::Idle),
            new_folder: RwSignal::new(NewFolderForm::default()),
        }
    }

    fn shows_local_browser(self) -> bool {
        self.body_kind.get() == DialogBodyKind::LocalBrowser
    }

    pub(super) fn begin_submit(self) -> u64 {
        let attempt = self.submit_seq.get_untracked().wrapping_add(1);
        self.submit_seq.set(attempt);
        self.form_error.set(None);
        self.submitting.set(true);
        attempt
    }

    pub(super) fn is_current_submit(self, attempt: u64) -> bool {
        !self.submit_seq.is_disposed() && self.submit_seq.get_untracked() == attempt
    }

    fn invalidate_submit(self) {
        self.submit_seq.update(|seq| *seq = seq.wrapping_add(1));
        self.submitting.set(false);
    }

    fn discard_new_folder_draft(self) {
        if self.new_folder.with_untracked(NewFolderForm::is_open) {
            self.new_folder.update(NewFolderForm::discard);
        }
    }
}

#[component]
pub fn ProjectFormSheet(
    url_state: ReadSignal<UrlState>,
    set_url_state: WriteSignal<UrlState>,
    projects: ReadSignal<Vec<ProjectRecord>>,
    submitting: RwSignal<bool>,
    on_project_created: Callback<ProjectRecord>,
    on_toast: Callback<(String, bool)>,
) -> impl IntoView {
    let st = BrowserState::new(url_state, set_url_state, projects, submitting);
    setup_reset_effects(st);
    setup_browse_effect(st);

    let close_sheet = build_close_sheet_callback(st);
    let navigate_to = build_navigate_callback(st);
    let go_back = build_back_callback(st);
    let on_submit = Callback::new(move |()| {
        submit_project_form(st, close_sheet, on_project_created, on_toast);
    });
    let on_delete = Callback::new(move |force: bool| delete_editing_project(st, force, on_toast));

    let is_open = Memo::new(move |_| {
        matches!(
            url_state.get().view,
            SheetView::AddProject | SheetView::EditProject
        )
    });

    let dialog_cls = move || {
        if st.shows_local_browser() {
            format!(
                "{GLASS_SHEET} {RISE} pointer-events-auto w-[min(920px,100%)] max-w-full h-[min(640px,100%)] max-h-full max-sm:w-full max-sm:h-full max-sm:rounded-none min-w-0 min-h-0 overflow-hidden flex flex-col"
            )
        } else {
            format!(
                "{GLASS_SHEET} {RISE} pointer-events-auto w-[min(548px,100%)] max-w-full max-h-full max-sm:w-full max-sm:h-full max-sm:rounded-none min-w-0 min-h-0 overflow-hidden flex flex-col"
            )
        }
    };

    view! {
        <Show when=move || is_open.get()>
            <div class="fixed z-[35] inset-x-4 top-20 bottom-[88px] max-sm:inset-0 max-sm:bottom-[var(--kb-inset,0px)] grid place-items-center pointer-events-none">
                <section
                    class=dialog_cls
                    role="dialog"
                    aria-modal="true"
                    aria-labelledby="project-form-title"
                    on:click=move |event| event.stop_propagation()
                >
                    <BrowserHeader st=st on_close=close_sheet />
                    <Show when=move || st.url_state.get().view == SheetView::AddProject>
                        <SourceModeTabs st=st />
                    </Show>
                    <ProjectDialogBody
                        st=st
                        on_close=close_sheet
                        on_navigate=navigate_to
                        on_back=go_back
                        on_submit=on_submit
                        on_delete=on_delete
                        on_project_created=on_project_created
                        on_toast=on_toast
                    />
                </section>
            </div>
        </Show>
    }
}

fn build_close_sheet_callback(st: BrowserState) -> Callback<()> {
    Callback::new(move |()| {
        if st.submitting.get_untracked() {
            return;
        }
        st.invalidate_submit();
        st.discard_new_folder_draft();
        st.delete_confirm.set(DeleteConfirmState::Idle);
        st.dir.set(None);
        st.show_hidden.set(false);
        st.set_url_state.update(|state| {
            state.view = SheetView::None;
            state.edit_project = None;
        });
    })
}

fn build_navigate_callback(st: BrowserState) -> Callback<String> {
    Callback::new(move |target: String| {
        if let Some(prev) = st.listing.get_untracked().map(|data| data.current_path)
            && prev != target
        {
            st.history.update(|stack| {
                if stack.last().map(String::as_str) != Some(prev.as_str()) {
                    stack.push(prev);
                }
            });
        }
        if !st.filter.get_untracked().is_empty() {
            st.filter.set(String::new());
        }
        if st.editing_path.get_untracked() {
            st.editing_path.set(false);
        }
        if st.form_error.get_untracked().is_some() {
            st.form_error.set(None);
        }
        if st.browse_error.get_untracked().is_some() {
            st.browse_error.set(None);
        }
        st.discard_new_folder_draft();
        st.dir.set(Some(target));
    })
}

fn build_back_callback(st: BrowserState) -> Callback<()> {
    Callback::new(move |()| {
        let mut prev_dir = None;
        st.history.update(|stack| prev_dir = stack.pop());
        if let Some(target) = prev_dir {
            st.filter.set(String::new());
            st.editing_path.set(false);
            st.browse_error.set(None);
            st.discard_new_folder_draft();
            st.dir.set(Some(target));
        }
    })
}

#[component]
fn ProjectDialogBody(
    st: BrowserState,
    on_close: Callback<()>,
    on_navigate: Callback<String>,
    on_back: Callback<()>,
    on_submit: Callback<()>,
    on_delete: Callback<bool>,
    on_project_created: Callback<ProjectRecord>,
    on_toast: Callback<(String, bool)>,
) -> impl IntoView {
    move || match st.body_kind.get() {
        DialogBodyKind::NewGit => view! {
            <NewGitProjectForm
                st=st
                on_close=on_close
                on_project_created=on_project_created
                on_toast=on_toast
            />
        }
        .into_any(),
        DialogBodyKind::CloneGit => view! {
            <CloneGitProjectForm
                st=st
                on_close=on_close
                on_project_created=on_project_created
                on_toast=on_toast
            />
        }
        .into_any(),
        DialogBodyKind::LocalBrowser => view! {
            <LocalBrowserPane
                st=st
                on_close=on_close
                on_navigate=on_navigate
                on_back=on_back
                on_submit=on_submit
                on_delete=on_delete
            />
        }
        .into_any(),
        DialogBodyKind::EditManagedGit => view! {
            <EditManagedGitForm
                st=st
                on_close=on_close
                on_delete=on_delete
                on_toast=on_toast
            />
        }
        .into_any(),
        DialogBodyKind::LoadingProject => view! {
            <div class="px-5 py-6 text-[13px] text-text-faint">"Loading project…"</div>
        }
        .into_any(),
        DialogBodyKind::None => ().into_any(),
    }
}

#[component]
fn LocalBrowserPane(
    st: BrowserState,
    on_close: Callback<()>,
    on_navigate: Callback<String>,
    on_back: Callback<()>,
    on_submit: Callback<()>,
    on_delete: Callback<bool>,
) -> impl IntoView {
    view! {
        <div class="flex-1 min-h-0 min-w-0 grid grid-cols-[minmax(0,1fr)] grid-rows-[auto_minmax(0,1fr)_auto]">
            <BrowserToolbar st=st on_navigate=on_navigate on_back=on_back />
            <BrowserBody st=st on_navigate=on_navigate />
            <ProjectFormFooter
                st=st
                on_close=on_close
                on_submit=on_submit
                on_delete=on_delete
            />
        </div>
    }
}

#[component]
fn BrowserHeader(st: BrowserState, on_close: Callback<()>) -> impl IntoView {
    view! {
        <header class="flex-none flex items-center gap-3 pt-3.5 pr-3.5 pb-2.5 pl-5 max-sm:grid max-sm:grid-cols-[minmax(0,1fr)_auto] max-sm:pt-2.5 max-sm:pr-2 max-sm:pb-2 max-sm:pl-3.5 max-sm:gap-y-1 max-sm:gap-x-2 min-w-0">
            <h2 id="project-form-title" class="font-display text-[17px] font-semibold tracking-[-0.012em] max-sm:col-start-1 max-sm:row-start-1">
                {move || if st.url_state.get().view == SheetView::EditProject {
                    "Edit project"
                } else {
                    "Add project"
                }}
            </h2>
            <Show when=move || st.shows_local_browser()>
                <span class="flex items-center gap-[7px] h-7 px-2.5 rounded-md bg-well text-[12.5px] text-text-muted whitespace-nowrap max-sm:col-start-1 max-sm:row-start-2 max-sm:justify-self-start max-sm:max-w-full max-sm:overflow-hidden max-sm:text-ellipsis">
                    <IconServer class="!w-[15px] !h-[15px]" />
                    "Server: "
                    <b class="font-semibold text-text">
                        {move || st.listing.get().map_or_else(
                            || String::from("…"),
                            |data| data.host_name,
                        )}
                    </b>
                </span>
            </Show>
            <span class="flex-1 max-sm:hidden"></span>
            <Show when=move || st.shows_local_browser()>
                <button
                    type="button"
                    class="group flex items-center gap-2.5 h-9 px-2.5 rounded-[7px] text-[13px] text-text-muted hover:bg-glass-hover hover:text-text whitespace-nowrap cursor-pointer max-sm:col-start-2 max-sm:row-start-2 max-sm:justify-self-end"
                    role="switch"
                    aria-checked=move || if st.show_hidden.get() { "true" } else { "false" }
                    on:click=move |_| {
                        st.show_hidden.update(|flag| *flag = !*flag);
                    }
                >
                    <span>"Hidden files"</span>
                    <span class="w-8 h-[18px] rounded-[5px] bg-trail group-aria-[checked=true]:bg-accent relative transition-colors" aria-hidden="true">
                        <span class="block absolute top-0.5 left-0.5 w-3.5 h-3.5 rounded-[3px] bg-text group-aria-[checked=true]:translate-x-3.5 group-aria-[checked=true]:bg-on-accent transition-transform"></span>
                    </span>
                </button>
            </Show>
            <button
                type="button"
                class=format!("{ICON_BTN} disabled:opacity-45 disabled:cursor-default max-sm:col-start-2 max-sm:row-start-1 max-sm:justify-self-end")
                aria-label="Close"
                disabled=move || st.submitting.get()
                on:click=move |_| on_close.run(())
            >
                <IconClose />
            </button>
        </header>
    }
}

#[component]
fn BrowserToolbar(
    st: BrowserState,
    on_navigate: Callback<String>,
    on_back: Callback<()>,
) -> impl IntoView {
    let access = use_context::<AccessCtx>();
    let can_mkdir = Memo::new(move |_| access.is_some_and(AccessCtx::can_host_fs_mkdir));
    let can_go_back = move || !st.history.get().is_empty();
    let parent_path = move || st.listing.get().and_then(|data| data.parent_path);

    let start_edit_path = move |_| {
        let current = st
            .listing
            .get_untracked()
            .map(|data| data.current_path)
            .or_else(|| st.dir.get_untracked())
            .unwrap_or_else(|| String::from("/"));
        st.path_input.set(current);
        st.editing_path.set(true);
    };

    view! {
        <div class="flex items-center gap-2 px-3.5 pb-2.5 max-sm:flex-wrap max-sm:px-2.5 max-sm:pb-2 min-w-0">
            <div class="flex items-center gap-0.5 flex-none">
                <button
                    type="button"
                    class=NAV_BTN
                    title="Back"
                    aria-label="Back"
                    disabled=move || !can_go_back()
                    on:click=move |_| on_back.run(())
                >
                    <IconArrowLeft />
                </button>
                <button
                    type="button"
                    class=NAV_BTN
                    title="Parent folder"
                    aria-label="Parent folder"
                    disabled=move || parent_path().is_none()
                    on:click=move |_| {
                        if let Some(parent) = parent_path() {
                            on_navigate.run(parent);
                        }
                    }
                >
                    <IconArrowUp />
                </button>
                <Show when=move || can_mkdir.get()>
                    <button
                        type="button"
                        class=format!("{NAV_BTN} {COARSE_TOUCH_TARGET}")
                        title="New folder"
                        aria-label="New folder"
                        aria-expanded=move || if st.new_folder.with(NewFolderForm::is_open) { "true" } else { "false" }
                        disabled=move || {
                            st.listing.with(Option::is_none) || st.new_folder.with(NewFolderForm::is_creating)
                        }
                        on:click=move |_| st.new_folder.update(NewFolderForm::toggle)
                    >
                        <IconFolderPlus />
                    </button>
                </Show>
            </div>

            {move || if st.editing_path.get() {
                view! {
                    <form
                        class="flex-1 min-w-0 flex items-center gap-1.5"
                        on:submit=move |event| {
                            event.prevent_default();
                            let raw = st.path_input.get_untracked().trim().to_owned();
                            if !raw.is_empty() {
                                on_navigate.run(raw);
                            }
                        }
                    >
                        <input
                            type="text"
                            class="flex-1 min-w-0 h-9 px-2.5 rounded-[7px] border-0 bg-field font-mono [font-variant-ligatures:none] text-[13px] max-sm:text-[16px] shadow-[inset_0_0_0_1px_var(--focus)]"
                            placeholder="/path/on/server or ~/Projects"
                            prop:value=move || st.path_input.get()
                            on:input=move |event| st.path_input.set(event_target_value(&event))
                            on:keydown=move |event| {
                                if event.key() == "Escape" {
                                    event.stop_propagation();
                                    st.editing_path.set(false);
                                }
                            }
                        />
                        <button type="submit" class=format!("{BTN} !min-h-[34px] !px-3")>"Go"</button>
                        <button
                            type="button"
                            class=NAV_BTN
                            aria-label="Cancel path edit"
                            on:click=move |_| st.editing_path.set(false)
                        >
                            <IconClose />
                        </button>
                    </form>
                }.into_any()
            } else {
                view! {
                    <div class="flex-1 min-w-0 h-9 flex items-center gap-1 pr-1 pl-2 rounded-[7px] bg-well shadow-[inset_0_0_0_1px_var(--edge)]" on:dblclick=start_edit_path>
                        <nav class="flex-1 min-w-0 flex items-center gap-0.5 overflow-x-auto [scrollbar-width:none] whitespace-nowrap" aria-label="Server folder path">
                            {move || render_breadcrumbs(st, on_navigate)}
                        </nav>
                        <button
                            type="button"
                            class=NAV_BTN
                            title="Type or paste server path"
                            aria-label="Edit path"
                            on:click=start_edit_path
                        >
                            <IconPencil />
                        </button>
                    </div>
                }.into_any()
            }}

            <div class="flex-[0_0_190px] max-sm:flex-[1_0_100%] min-w-0 h-9 flex items-center gap-[7px] pr-2 pl-2.5 rounded-[7px] bg-field shadow-[inset_0_0_0_1px_var(--edge)]">
                <IconSearch class="!w-[15px] !h-[15px] text-text-faint" />
                <input
                    type="text"
                    class="flex-1 min-w-0 border-0 bg-transparent text-[13px] max-sm:text-[16px] outline-none"
                    placeholder="Filter…"
                    aria-label="Filter current folder"
                    prop:value=move || st.filter.get()
                    on:input=move |event| st.filter.set(event_target_value(&event))
                    on:keydown=move |event| {
                        if event.key() == "Escape" && !st.filter.get_untracked().is_empty() {
                            event.stop_propagation();
                            st.filter.set(String::new());
                        }
                    }
                />
                <Show when=move || !st.filter.get().is_empty()>
                    <button
                        type="button"
                        class="w-6 h-6 flex-none grid place-items-center rounded-[5px] text-text-faint hover:bg-glass-hover hover:text-text cursor-pointer"
                        aria-label="Clear filter"
                        on:click=move |_| st.filter.set(String::new())
                    >
                        <IconClose class="!w-[13px] !h-[13px]" />
                    </button>
                </Show>
            </div>
        </div>
    }
}

fn render_breadcrumbs(st: BrowserState, on_navigate: Callback<String>) -> Vec<AnyView> {
    let Some(data) = st.listing.get() else {
        return Vec::new();
    };
    let total = data.breadcrumbs.len();
    data.breadcrumbs
        .into_iter()
        .enumerate()
        .map(|(index, crumb)| {
            let is_last = index + 1 == total;
            let target = crumb.path.clone();
            view! {
                <>
                    {(index != 0).then(|| view! { <IconChevronRight class="!w-[13px] !h-[13px] text-text-faint" /> })}
                    <button
                        type="button"
                        class="h-7 px-[7px] rounded-[5px] font-mono [font-variant-ligatures:none] text-[12.5px] text-text-muted hover:bg-glass-hover hover:text-text aria-[current=page]:text-text aria-[current=page]:font-semibold flex items-center cursor-pointer"
                        aria-current=if is_last { Some("page") } else { None }
                        on:click=move |event| {
                            event.stop_propagation();
                            on_navigate.run(target.clone());
                        }
                    >
                        {crumb.label}
                    </button>
                </>
            }
            .into_any()
        })
        .collect()
}

#[component]
fn BrowserBody(st: BrowserState, on_navigate: Callback<String>) -> impl IntoView {
    view! {
        <div class="grid grid-cols-[184px_minmax(0,1fr)] max-sm:grid-cols-[minmax(0,1fr)] max-sm:grid-rows-[auto_minmax(0,1fr)] gap-0.5 mx-3.5 max-sm:mx-2.5 rounded-lg overflow-hidden min-w-0 min-h-0">
            <aside class="bg-well px-1.5 py-2 overflow-auto overscroll-contain min-w-0 min-h-0 flex flex-col gap-0.5 max-sm:flex-row max-sm:overflow-x-auto max-sm:overflow-y-hidden max-sm:p-1 max-sm:touch-pan-x" aria-label="Server places">
                {move || {
                    let Some(data) = st.listing.get() else {
                        return Vec::new();
                    };
                    let current = data.current_path;
                    data.places
                        .into_iter()
                        .map(|place| {
                            let is_active = place.path == current;
                            let is_home = place.label == "Home";
                            let target = place.path.clone();
                            let cls = if is_active {
                                "w-full max-sm:w-auto max-sm:flex-none min-h-[36px] [@media(pointer:coarse)]:min-h-[44px] flex items-center gap-[9px] px-2.5 rounded-md text-left text-[13.5px] bg-glass-raised text-text font-medium transition-colors cursor-pointer"
                            } else {
                                "w-full max-sm:w-auto max-sm:flex-none min-h-[36px] [@media(pointer:coarse)]:min-h-[44px] flex items-center gap-[9px] px-2.5 rounded-md text-left text-[13.5px] text-text-muted hover:bg-glass-hover hover:text-text transition-colors cursor-pointer"
                            };
                            view! {
                                <button
                                    type="button"
                                    class=cls
                                    title=place.path
                                    on:click=move |event| {
                                        event.stop_propagation();
                                        on_navigate.run(target.clone());
                                    }
                                >
                                    {if is_home {
                                        view! { <IconHome /> }.into_any()
                                    } else {
                                        view! { <IconFolder class="text-accent-text" /> }.into_any()
                                    }}
                                    <span>{place.label}</span>
                                </button>
                            }
                        })
                        .collect::<Vec<_>>()
                }}
            </aside>

            <div class="bg-[color-mix(in_oklch,var(--well)_74%,transparent)] flex flex-col min-w-0 min-h-0 overflow-hidden">
                <Show when=move || st.browse_error.get().is_some()>
                    <div class="flex items-center justify-between gap-2.5 px-3 py-2 bg-[color-mix(in_oklch,var(--danger)_16%,transparent)] text-danger-text text-[12.5px]" role="alert">
                        <span>{move || st.browse_error.get().unwrap_or_default()}</span>
                        <button
                            type="button"
                            class="w-6 h-6 flex-none grid place-items-center rounded-[5px] text-text-faint hover:bg-glass-hover hover:text-text cursor-pointer"
                            aria-label="Dismiss error"
                            on:click=move |_| st.browse_error.set(None)
                        >
                            <IconClose class="!w-[13px] !h-[13px]" />
                        </button>
                    </div>
                </Show>

                <Show when=move || st.new_folder.with(NewFolderForm::is_open)>
                    <NewFolderRow st=st on_navigate=on_navigate />
                </Show>

                <div class="flex-1 min-w-0 min-h-0 overflow-y-auto overflow-x-hidden overscroll-contain touch-pan-y p-1.5" role="list">
                    {move || render_directory_list(st, on_navigate)}
                </div>
            </div>
        </div>
    }
}

fn render_directory_list(st: BrowserState, on_navigate: Callback<String>) -> AnyView {
    let none_cls = "px-3 py-3.5 text-[13px] text-text-faint";
    let Some(data) = st.listing.get() else {
        let message = if st.loading.get() {
            "Reading server folder…"
        } else {
            "No folder loaded"
        };
        return view! { <p class=none_cls>{message}</p> }.into_any();
    };

    let needle = st.filter.get().trim().to_lowercase();
    let entries: Vec<FsEntry> = if needle.is_empty() {
        data.entries
    } else {
        data.entries
            .into_iter()
            .filter(|entry| entry.name.to_lowercase().contains(&needle))
            .collect()
    };

    if entries.is_empty() {
        let msg = if needle.is_empty() {
            "This folder is empty"
        } else {
            "No matching folders or files"
        };
        return view! { <p class=none_cls>{msg}</p> }.into_any();
    }

    let truncated = data.truncated;
    view! {
        <>
            {entries
                .into_iter()
                .map(|entry| render_dir_entry(entry, on_navigate))
                .collect_view()}
            {truncated.then(|| view! {
                <p class=none_cls>"Showing first 1,000 items — use the path bar or filter to narrow down."</p>
            })}
        </>
    }
    .into_any()
}

fn render_dir_entry(entry: FsEntry, on_navigate: Callback<String>) -> AnyView {
    let is_dir = entry.kind == FsEntryKind::Directory;
    let name_cls = if entry.hidden {
        "flex-1 min-w-0 overflow-hidden text-ellipsis whitespace-nowrap text-text-muted"
    } else {
        "flex-1 min-w-0 overflow-hidden text-ellipsis whitespace-nowrap"
    };

    if is_dir {
        let target = entry.path.clone();
        let is_git = entry.is_git_repo;
        view! {
            <button
                type="button"
                class="w-full min-h-[36px] [@media(pointer:coarse)]:min-h-[44px] flex items-center gap-2.5 px-2.5 rounded-md text-left text-[13.5px] hover:bg-glass-hover transition-colors cursor-pointer"
                title=entry.path
                on:click=move |event| {
                    event.stop_propagation();
                    on_navigate.run(target.clone());
                }
            >
                <IconFolder class="!w-[17px] !h-[17px] text-accent-text" />
                <span class=name_cls>{entry.name}</span>
                {is_git.then(|| view! {
                    <span class="inline-flex items-center gap-1 px-1.5 py-0.5 rounded-[5px] bg-glass-hover text-[11.5px] text-text-muted flex-none" title="Git repository">
                        <IconGitBranch class="!w-[13px] !h-[13px]" />
                        <span>"git"</span>
                    </span>
                })}
                <IconChevronRight class="!w-[14px] !h-[14px] text-text-faint" />
            </button>
        }
        .into_any()
    } else {
        view! {
            <div class="w-full min-h-[36px] [@media(pointer:coarse)]:min-h-[44px] flex items-center gap-2.5 px-2.5 rounded-md text-left text-[13.5px] text-text-faint cursor-default" title=entry.path>
                <IconFile class="!w-[17px] !h-[17px] text-text-faint" />
                <span class=name_cls>{entry.name}</span>
            </div>
        }
        .into_any()
    }
}

#[component]
fn ProjectFormFooter(
    st: BrowserState,
    on_close: Callback<()>,
    on_submit: Callback<()>,
    on_delete: Callback<bool>,
) -> impl IntoView {
    view! {
        <form
            class="flex flex-col gap-2.5 pt-3 px-4 pb-3.5 max-sm:px-3 min-w-0"
            on:submit=move |event| {
                event.prevent_default();
                on_submit.run(());
            }
        >
            <div class="flex items-center gap-2.5 px-2.5 py-1.5 rounded-md bg-well text-[12.5px]">
                <span class="text-text-faint font-semibold flex-none">"Folder"</span>
                <span class="text-text font-mono [font-variant-ligatures:none] text-[12.5px] overflow-hidden text-ellipsis whitespace-nowrap">
                    {move || st.listing.get().map_or_else(
                        || String::from("…"),
                        |data| data.current_path,
                    )}
                </span>
            </div>

            <div class="flex flex-wrap items-end gap-3.5 max-sm:flex-col max-sm:items-stretch max-sm:gap-2.5">
                <div class="flex flex-col gap-[5px] flex-[1_1_240px] max-sm:flex-none min-w-0">
                    <label for="project-name-input" class="text-[12.5px] font-medium text-text-muted">"Project name"</label>
                    <input
                        id="project-name-input"
                        type="text"
                        class="h-[38px] px-3 rounded-[7px] border-0 bg-field text-sm max-sm:text-[16px] font-medium shadow-[inset_0_0_0_1px_var(--edge)] disabled:text-text-muted focus-visible:outline-2 focus-visible:outline-focus aria-[invalid=true]:shadow-[inset_0_0_0_1px_var(--danger-text)]"
                        placeholder="e.g. workflow-skills"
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

                <div class="ml-auto max-sm:ml-0 flex items-center justify-end gap-2">
                    <Show when=move || st.url_state.get().view == SheetView::EditProject>
                        <ProjectDeleteControls st=st on_delete=on_delete />
                    </Show>

                    <button
                        type="button"
                        class=BTN
                        disabled=move || st.submitting.get()
                        on:click=move |_| on_close.run(())
                    >
                        "Cancel"
                    </button>
                    <button
                        type="submit"
                        class=BTN_PRIMARY
                        disabled=move || {
                            st.submitting.get()
                                || st.listing.get().is_none()
                                || st.name_input.get().trim().is_empty()
                        }
                    >
                        {move || match (st.url_state.get().view, st.submitting.get()) {
                            (SheetView::EditProject, true) => "Saving…",
                            (SheetView::EditProject, false) => "Save changes",
                            (_, true) => "Adding…",
                            (_, false) => "Add project",
                        }}
                    </button>
                </div>
            </div>

            <Show when=move || st.form_error.get().is_some()>
                <p class="text-[12.5px] text-danger-text w-full" role="alert">
                    {move || st.form_error.get().unwrap_or_default()}
                </p>
            </Show>
        </form>
    }
}

fn setup_reset_effects(st: BrowserState) {
    let initialized_key = RwSignal::new(Option::<String>::None);
    let reset = Effect::new(move |_| {
        let state = st.url_state.get();
        let next_key = match state.view {
            SheetView::AddProject => Some(String::from("add")),
            SheetView::EditProject => state.edit_project.as_ref().map(|id| format!("edit:{id}")),
            SheetView::None => None,
        };
        if next_key == initialized_key.get_untracked() {
            return;
        }
        initialized_key.set(next_key);
        st.invalidate_submit();
        st.form_error.set(None);
        st.browse_error.set(None);
        st.delete_confirm.set(DeleteConfirmState::Idle);
        st.filter.set(String::new());
        st.editing_path.set(false);
        st.discard_new_folder_draft();
        st.history.set(Vec::new());
        st.show_hidden.set(false);

        match state.view {
            SheetView::AddProject => {
                st.git.set(ProjectCreateDraft::default());
                st.name_input.set(String::new());
                st.name_touched.set(false);
                st.dir.set(None);
            }
            SheetView::EditProject => {
                if let Some(project) = st.editing_project.get() {
                    st.name_input.set(project.name.clone());
                    st.name_touched.set(true);
                    if is_managed_git(&project) {
                        st.dir.set(None);
                    } else {
                        st.dir.set(Some(project.root_path));
                    }
                } else {
                    st.dir.set(None);
                }
            }
            SheetView::None => {
                st.dir.set(None);
            }
        }
    });

    on_cleanup(move || reset.stop());

    let hydrate = Effect::new(move |_| {
        if let Some(project) = st.editing_project.get()
            && !st.name_touched.get_untracked()
        {
            st.name_input.set(project.name.clone());
            st.name_touched.set(true);
            if !is_managed_git(&project) && st.dir.get_untracked().is_none() {
                st.dir.set(Some(project.root_path));
            }
        }
    });
    on_cleanup(move || hydrate.stop());
}

#[component]
fn ProjectDeleteControls(st: BrowserState, on_delete: Callback<bool>) -> impl IntoView {
    let access = use_context::<AccessCtx>();
    let can_delete = Memo::new(move |_| {
        st.url_state.with(|state| {
            state
                .edit_project
                .as_deref()
                .is_some_and(|id| access.is_some_and(|a| a.can_project_delete(id)))
        })
    });
    move || {
        if !can_delete.get() {
            return ().into_any();
        }
        match st.delete_confirm.get() {
        DeleteConfirmState::Idle => view! {
            <button
                type="button"
                class=BTN_DANGER_GHOST
                disabled=move || st.submitting.get()
                on:click=move |_| {
                    st.form_error.set(None);
                    st.delete_confirm.set(DeleteConfirmState::Confirm);
                }
            >
                "Remove project"
            </button>
        }
        .into_any(),
        DeleteConfirmState::Confirm => view! {
            <span class="inline-flex items-center gap-2 py-0.5 pr-1.5 pl-2.5 rounded-[7px] bg-well text-[13px] text-text-muted">
                <span>"Remove project?"</span>
                <button
                    type="button"
                    class=BTN
                    disabled=move || st.submitting.get()
                    on:click=move |_| st.delete_confirm.set(DeleteConfirmState::Idle)
                >
                    "Keep"
                </button>
                <button
                    type="button"
                    class=BTN_DANGER
                    disabled=move || st.submitting.get()
                    on:click=move |_| on_delete.run(false)
                >
                    {move || if st.submitting.get() { "Removing…" } else { "Remove" }}
                </button>
            </span>
        }
        .into_any(),
        DeleteConfirmState::ConfirmForce => view! {
            <span class="inline-flex items-center gap-2 py-0.5 pr-1.5 pl-2.5 rounded-[7px] bg-well text-[13px] text-text-muted">
                <span>"Force delete all?"</span>
                <button
                    type="button"
                    class=BTN
                    disabled=move || st.submitting.get()
                    on:click=move |_| {
                        st.form_error.set(None);
                        st.delete_confirm.set(DeleteConfirmState::Idle);
                    }
                >
                    "Keep"
                </button>
                <button
                    type="button"
                    class=BTN_DANGER
                    disabled=move || st.submitting.get()
                    on:click=move |_| on_delete.run(true)
                >
                    {move || if st.submitting.get() { "Deleting…" } else { "Force delete all" }}
                </button>
            </span>
        }
        .into_any(),
    }
    }
}

fn setup_browse_effect(st: BrowserState) {
    let req_seq = RwSignal::new(0_u64);
    let query = Memo::new(move |_| {
        st.shows_local_browser()
            .then_some((st.dir.get(), st.show_hidden.get()))
    });

    let loader = Effect::new(move |_| {
        let Some((dir, show_hidden)) = query.get() else {
            return;
        };
        let seq = req_seq.get_untracked().wrapping_add(1);
        req_seq.set(seq);
        st.loading.set(true);
        st.browse_error.set(None);

        spawn_local(async move {
            match api::browse_fs(dir.as_deref(), show_hidden).await {
                Ok(data) => {
                    if req_seq.is_disposed() || req_seq.get_untracked() != seq {
                        return;
                    }
                    let suggested = folder_basename(&data.current_path);
                    st.listing.set(Some(data));
                    st.loading.set(false);
                    if !st.name_touched.get_untracked() && !suggested.is_empty() {
                        st.name_input.set(suggested);
                    }
                }
                Err(err) => {
                    if req_seq.is_disposed() || req_seq.get_untracked() != seq {
                        return;
                    }
                    st.loading.set(false);
                    st.browse_error.set(Some(err.to_string()));
                }
            }
        });
    });
    on_cleanup(move || loader.stop());
}

enum SubmittedProject {
    Saved,
    Added(ProjectRecord),
}

fn submit_project_form(
    st: BrowserState,
    close_sheet: Callback<()>,
    on_project_created: Callback<ProjectRecord>,
    on_toast: Callback<(String, bool)>,
) {
    if st.submitting.get_untracked() {
        return;
    }
    let Some(current_dir) = st
        .listing
        .get_untracked()
        .map(|data| data.current_path)
        .or_else(|| st.dir.get_untracked())
    else {
        st.form_error
            .set(Some(String::from("Pick a folder on the server first.")));
        return;
    };

    let trimmed_name = st.name_input.get_untracked().trim().to_owned();
    if trimmed_name.is_empty() {
        st.form_error
            .set(Some(String::from("Enter a project name.")));
        return;
    }

    let attempt_id = st.begin_submit();
    let view = st.url_state.get_untracked().view;
    let edit_id = st.url_state.get_untracked().edit_project;

    spawn_local(async move {
        let result = match (view, edit_id) {
            (SheetView::EditProject, Some(id)) => api::update_project(
                &id,
                &UpdateProjectRequest {
                    name: trimmed_name.clone(),
                    root_path: Some(current_dir),
                },
            )
            .await
            .map(|()| SubmittedProject::Saved),
            _ => api::create_project(&CreateProjectRequest::Local {
                name: trimmed_name.clone(),
                root_path: current_dir,
            })
            .await
            .map(SubmittedProject::Added),
        };

        if !st.is_current_submit(attempt_id) {
            return;
        }
        st.submitting.set(false);
        match result {
            Ok(SubmittedProject::Saved) => {
                close_sheet.run(());
                on_toast.run((format!("Saved {trimmed_name}"), false));
            }
            Ok(SubmittedProject::Added(created)) => {
                let message = format!("Added {}", created.name);
                close_sheet.run(());
                on_project_created.run(created);
                on_toast.run((message, false));
            }
            Err(err) => {
                st.form_error.set(Some(err.to_string()));
            }
        }
    });
}

fn delete_editing_project(st: BrowserState, force: bool, on_toast: Callback<(String, bool)>) {
    let Some(id) = st.url_state.get_untracked().edit_project else {
        return;
    };
    if st.submitting.get_untracked() {
        return;
    }
    let removed_name = st
        .editing_project
        .get_untracked()
        .map_or_else(|| String::from("project"), |project| project.name);
    let attempt_id = st.begin_submit();

    spawn_local(async move {
        let result = api::delete_project(&id, force).await;
        if !st.is_current_submit(attempt_id) {
            return;
        }
        st.submitting.set(false);
        match result {
            Ok(()) => {
                st.delete_confirm.set(DeleteConfirmState::Idle);
                st.dir.set(None);
                st.show_hidden.set(false);
                st.set_url_state.update(|state| {
                    if state.project_id() == Some(id.as_str()) {
                        state.switch_project(None);
                    }
                    state.view = SheetView::None;
                    state.edit_project = None;
                });
                on_toast.run((format!("Removed {removed_name}"), false));
            }
            Err(err) => {
                if !force && err.is_server_code(409, "project_has_dirty_worktrees") {
                    st.delete_confirm.set(DeleteConfirmState::ConfirmForce);
                } else {
                    st.delete_confirm.set(DeleteConfirmState::Idle);
                }
                st.form_error.set(Some(err.to_string()));
            }
        }
    });
}

fn folder_basename(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return String::from("root");
    }
    trimmed.rsplit('/').next().unwrap_or(trimmed).to_owned()
}
