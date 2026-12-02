// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    CreateProjectRequest, FsBrowseResponse, FsEntry, FsEntryKind, ProjectRecord,
    UpdateProjectRequest,
};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::api;
use crate::icons::{
    IconArrowLeft, IconArrowUp, IconChevronRight, IconClose, IconFile, IconFolder, IconGitBranch,
    IconHome, IconPencil, IconSearch, IconServer,
};
use crate::url_state::{SheetView, UrlState};

#[derive(Clone, Copy)]
struct BrowserState {
    url_state: ReadSignal<UrlState>,
    set_url_state: WriteSignal<UrlState>,
    editing_project: Memo<Option<ProjectRecord>>,
    listing: RwSignal<Option<FsBrowseResponse>>,
    loading: RwSignal<bool>,
    browse_error: RwSignal<Option<String>>,
    req_seq: RwSignal<u64>,
    history: RwSignal<Vec<String>>,
    filter: RwSignal<String>,
    editing_path: RwSignal<bool>,
    path_input: RwSignal<String>,
    name_input: RwSignal<String>,
    name_touched: RwSignal<bool>,
    form_error: RwSignal<Option<String>>,
    submitting: RwSignal<bool>,
    confirm_delete: RwSignal<bool>,
    initialized_key: RwSignal<Option<String>>,
}

impl BrowserState {
    fn new(
        url_state: ReadSignal<UrlState>,
        set_url_state: WriteSignal<UrlState>,
        projects: ReadSignal<Vec<ProjectRecord>>,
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
        Self {
            url_state,
            set_url_state,
            editing_project,
            listing: RwSignal::new(None),
            loading: RwSignal::new(false),
            browse_error: RwSignal::new(None),
            req_seq: RwSignal::new(0),
            history: RwSignal::new(Vec::new()),
            filter: RwSignal::new(String::new()),
            editing_path: RwSignal::new(false),
            path_input: RwSignal::new(String::new()),
            name_input: RwSignal::new(String::new()),
            name_touched: RwSignal::new(false),
            form_error: RwSignal::new(None),
            submitting: RwSignal::new(false),
            confirm_delete: RwSignal::new(false),
            initialized_key: RwSignal::new(None),
        }
    }
}

#[component]
pub fn ProjectFormSheet(
    url_state: ReadSignal<UrlState>,
    set_url_state: WriteSignal<UrlState>,
    projects: ReadSignal<Vec<ProjectRecord>>,
    on_toast: Callback<(String, bool)>,
) -> impl IntoView {
    let st = BrowserState::new(url_state, set_url_state, projects);
    setup_reset_effects(st);
    setup_browse_effect(st);

    let close_sheet = Callback::new(move |()| {
        set_url_state.update(|state| {
            state.view = SheetView::None;
            state.edit_project = None;
            state.dir = None;
            state.show_hidden = false;
        });
    });

    let navigate_to = Callback::new(move |target: String| {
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
        set_url_state.update(|state| state.dir = Some(target));
    });

    let go_back = Callback::new(move |()| {
        let mut prev_dir = None;
        st.history.update(|stack| prev_dir = stack.pop());
        if let Some(target) = prev_dir {
            st.filter.set(String::new());
            st.editing_path.set(false);
            st.browse_error.set(None);
            set_url_state.update(|state| state.dir = Some(target));
        }
    });

    let on_submit = Callback::new(move |()| submit_project_form(st, close_sheet, on_toast));
    let on_delete = Callback::new(move |()| delete_editing_project(st, on_toast));

    let is_open = Memo::new(move |_| {
        matches!(
            url_state.get().view,
            SheetView::AddProject | SheetView::EditProject
        )
    });

    view! {
        <Show when=move || is_open.get()>
            <div class="browser-wrap">
                <section
                    class="glass sheet browser rise"
                    role="dialog"
                    aria-modal="true"
                    aria-labelledby="project-form-title"
                    on:click=move |event| event.stop_propagation()
                >
                    <BrowserHeader st=st on_close=close_sheet />
                    <BrowserToolbar st=st on_navigate=navigate_to on_back=go_back />
                    <BrowserBody st=st on_navigate=navigate_to />
                    <ProjectFormFooter
                        st=st
                        on_close=close_sheet
                        on_submit=on_submit
                        on_delete=on_delete
                    />
                </section>
            </div>
        </Show>
    }
}

#[component]
fn BrowserHeader(st: BrowserState, on_close: Callback<()>) -> impl IntoView {
    view! {
        <header class="b-head">
            <h2 id="project-form-title">
                {move || if st.url_state.get().view == SheetView::EditProject {
                    "Edit project"
                } else {
                    "Add project"
                }}
            </h2>
            <span class="host">
                <IconServer />
                "Server: "
                <b>
                    {move || st.listing.get().map_or_else(
                        || String::from("…"),
                        |data| data.host_name,
                    )}
                </b>
            </span>
            <span class="spacer"></span>
            <button
                type="button"
                class="switch"
                role="switch"
                aria-checked=move || if st.url_state.get().show_hidden { "true" } else { "false" }
                on:click=move |_| {
                    st.set_url_state.update(|state| {
                        state.show_hidden = !state.show_hidden;
                    });
                }
            >
                <span>"Hidden files"</span>
                <span class="track" aria-hidden="true"></span>
            </button>
            <button
                type="button"
                class="icon-btn"
                aria-label="Close"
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
    let can_go_back = move || !st.history.get().is_empty();
    let parent_path = move || st.listing.get().and_then(|data| data.parent_path);

    let start_edit_path = move |_| {
        let current = st
            .listing
            .get_untracked()
            .map(|data| data.current_path)
            .or_else(|| st.url_state.get_untracked().dir)
            .unwrap_or_else(|| String::from("/"));
        st.path_input.set(current);
        st.editing_path.set(true);
    };

    view! {
        <div class="b-nav">
            <div class="b-nav-btns">
                <button
                    type="button"
                    class="nav-btn"
                    title="Back"
                    aria-label="Back"
                    disabled=move || !can_go_back()
                    on:click=move |_| on_back.run(())
                >
                    <IconArrowLeft />
                </button>
                <button
                    type="button"
                    class="nav-btn"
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
            </div>

            {move || if st.editing_path.get() {
                view! {
                    <form
                        class="path-edit"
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
                            class="mono"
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
                        <button type="submit" class="btn">"Go"</button>
                        <button
                            type="button"
                            class="nav-btn"
                            aria-label="Cancel path edit"
                            on:click=move |_| st.editing_path.set(false)
                        >
                            <IconClose />
                        </button>
                    </form>
                }.into_any()
            } else {
                view! {
                    <div class="crumbs-bar" on:dblclick=start_edit_path>
                        <nav class="crumbs" aria-label="Server folder path">
                            {move || render_breadcrumbs(st, on_navigate)}
                        </nav>
                        <button
                            type="button"
                            class="nav-btn"
                            title="Type or paste server path"
                            aria-label="Edit path"
                            on:click=start_edit_path
                        >
                            <IconPencil />
                        </button>
                    </div>
                }.into_any()
            }}

            <div class="filter-box">
                <IconSearch />
                <input
                    type="text"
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
                        class="filter-clear"
                        aria-label="Clear filter"
                        on:click=move |_| st.filter.set(String::new())
                    >
                        <IconClose />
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
                    {(index != 0).then(|| view! { <IconChevronRight class="i sep" /> })}
                    <button
                        type="button"
                        class="crumb mono"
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
        <div class="b-body">
            <aside class="places" aria-label="Server places">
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
                            view! {
                                <button
                                    type="button"
                                    class=if is_active { "place on" } else { "place" }
                                    title=place.path
                                    on:click=move |event| {
                                        event.stop_propagation();
                                        on_navigate.run(target.clone());
                                    }
                                >
                                    {if is_home {
                                        view! { <IconHome /> }.into_any()
                                    } else {
                                        view! { <IconFolder class="i fold" /> }.into_any()
                                    }}
                                    <span>{place.label}</span>
                                </button>
                            }
                        })
                        .collect::<Vec<_>>()
                }}
            </aside>

            <div class="dir-pane">
                <Show when=move || st.browse_error.get().is_some()>
                    <div class="b-banner" role="alert">
                        <span>{move || st.browse_error.get().unwrap_or_default()}</span>
                        <button
                            type="button"
                            class="filter-clear"
                            aria-label="Dismiss error"
                            on:click=move |_| st.browse_error.set(None)
                        >
                            <IconClose />
                        </button>
                    </div>
                </Show>

                <div class="dir-list" role="list">
                    {move || render_directory_list(st, on_navigate)}
                </div>
            </div>
        </div>
    }
}

fn render_directory_list(st: BrowserState, on_navigate: Callback<String>) -> AnyView {
    let Some(data) = st.listing.get() else {
        let message = if st.loading.get() {
            "Reading server folder…"
        } else {
            "No folder loaded"
        };
        return view! { <p class="none">{message}</p> }.into_any();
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
        return view! { <p class="none">{msg}</p> }.into_any();
    }

    let truncated = data.truncated;
    view! {
        <>
            {entries
                .into_iter()
                .map(|entry| render_dir_entry(entry, on_navigate))
                .collect_view()}
            {truncated.then(|| view! {
                <p class="none">"Showing first 1,000 items — use the path bar or filter to narrow down."</p>
            })}
        </>
    }
    .into_any()
}

fn render_dir_entry(entry: FsEntry, on_navigate: Callback<String>) -> AnyView {
    let is_dir = entry.kind == FsEntryKind::Directory;
    let mut cls = String::from("f");
    if !is_dir {
        cls.push_str(" file");
    }
    if entry.hidden {
        cls.push_str(" hid");
    }

    if is_dir {
        let target = entry.path.clone();
        let is_git = entry.is_git_repo;
        view! {
            <button
                type="button"
                class=cls
                title=entry.path
                on:click=move |event| {
                    event.stop_propagation();
                    on_navigate.run(target.clone());
                }
            >
                <IconFolder class="i fold" />
                <span class="nm">{entry.name}</span>
                {is_git.then(|| view! {
                    <span class="git" title="Git repository">
                        <IconGitBranch />
                        <span>"git"</span>
                    </span>
                })}
                <IconChevronRight class="i more" />
            </button>
        }
        .into_any()
    } else {
        view! {
            <div class=cls title=entry.path>
                <IconFile />
                <span class="nm">{entry.name}</span>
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
    on_delete: Callback<()>,
) -> impl IntoView {
    view! {
        <form
            class="b-foot"
            on:submit=move |event| {
                event.prevent_default();
                on_submit.run(());
            }
        >
            <div class="sel-strip">
                <span class="sel-lbl">"Folder"</span>
                <span class="sel-path mono">
                    {move || st.listing.get().map_or_else(
                        || String::from("…"),
                        |data| data.current_path,
                    )}
                </span>
            </div>

            <div class="b-foot-row">
                <div class="field">
                    <label for="project-name-input">"Project name"</label>
                    <input
                        id="project-name-input"
                        type="text"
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

                <div class="acts">
                    <Show when=move || st.url_state.get().view == SheetView::EditProject>
                        {move || if st.confirm_delete.get() {
                            view! {
                                <span class="confirm-inline">
                                    <span>"Remove project?"</span>
                                    <button
                                        type="button"
                                        class="btn"
                                        disabled=move || st.submitting.get()
                                        on:click=move |_| st.confirm_delete.set(false)
                                    >
                                        "Keep"
                                    </button>
                                    <button
                                        type="button"
                                        class="btn danger"
                                        disabled=move || st.submitting.get()
                                        on:click=move |_| on_delete.run(())
                                    >
                                        "Remove"
                                    </button>
                                </span>
                            }.into_any()
                        } else {
                            view! {
                                <button
                                    type="button"
                                    class="btn danger-ghost"
                                    disabled=move || st.submitting.get()
                                    on:click=move |_| st.confirm_delete.set(true)
                                >
                                    "Remove project"
                                </button>
                            }.into_any()
                        }}
                    </Show>

                    <button
                        type="button"
                        class="btn"
                        disabled=move || st.submitting.get()
                        on:click=move |_| on_close.run(())
                    >
                        "Cancel"
                    </button>
                    <button
                        type="submit"
                        class="btn primary"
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
                <p class="err" role="alert">
                    {move || st.form_error.get().unwrap_or_default()}
                </p>
            </Show>
        </form>
    }
}

fn setup_reset_effects(st: BrowserState) {
    let _reset = Effect::new(move |_| {
        let state = st.url_state.get();
        let next_key = match state.view {
            SheetView::AddProject => Some(String::from("add")),
            SheetView::EditProject => state.edit_project.as_ref().map(|id| format!("edit:{id}")),
            SheetView::None | SheetView::Goals | SheetView::Ideas => None,
        };
        if next_key == st.initialized_key.get_untracked() {
            return;
        }
        st.initialized_key.set(next_key);
        st.form_error.set(None);
        st.browse_error.set(None);
        st.confirm_delete.set(false);
        st.submitting.set(false);
        st.filter.set(String::new());
        st.editing_path.set(false);
        st.history.set(Vec::new());

        match state.view {
            SheetView::AddProject => {
                st.name_input.set(String::new());
                st.name_touched.set(false);
            }
            SheetView::EditProject => {
                if let Some(project) = st.editing_project.get() {
                    st.name_input.set(project.name.clone());
                    st.name_touched.set(true);
                    if state.dir.is_none() {
                        st.set_url_state
                            .update(|current| current.dir = Some(project.root_path));
                    }
                }
            }
            SheetView::None | SheetView::Goals | SheetView::Ideas => {}
        }
    });

    let _hydrate = Effect::new(move |_| {
        if let Some(project) = st.editing_project.get()
            && !st.name_touched.get_untracked()
        {
            st.name_input.set(project.name.clone());
            st.name_touched.set(true);
            if st.url_state.get_untracked().dir.is_none() {
                st.set_url_state
                    .update(|current| current.dir = Some(project.root_path));
            }
        }
    });
}

fn setup_browse_effect(st: BrowserState) {
    let query = Memo::new(move |_| {
        let state = st.url_state.get();
        matches!(state.view, SheetView::AddProject | SheetView::EditProject)
            .then_some((state.dir, state.show_hidden))
    });

    let _loader = Effect::new(move |_| {
        let Some((dir, show_hidden)) = query.get() else {
            return;
        };
        let seq = st.req_seq.get_untracked().wrapping_add(1);
        st.req_seq.set(seq);
        st.loading.set(true);
        st.browse_error.set(None);

        spawn_local(async move {
            match api::browse_fs(dir.as_deref(), show_hidden).await {
                Ok(data) => {
                    if st.req_seq.get_untracked() != seq {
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
                    if st.req_seq.get_untracked() != seq {
                        return;
                    }
                    st.loading.set(false);
                    st.browse_error.set(Some(err.to_string()));
                }
            }
        });
    });
}

fn submit_project_form(
    st: BrowserState,
    close_sheet: Callback<()>,
    on_toast: Callback<(String, bool)>,
) {
    if st.submitting.get_untracked() {
        return;
    }
    let Some(current_dir) = st
        .listing
        .get_untracked()
        .map(|data| data.current_path)
        .or_else(|| st.url_state.get_untracked().dir)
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

    st.form_error.set(None);
    st.submitting.set(true);
    let view = st.url_state.get_untracked().view;
    let edit_id = st.url_state.get_untracked().edit_project;

    spawn_local(async move {
        let result = match (view, edit_id) {
            (SheetView::EditProject, Some(id)) => {
                api::update_project(
                    &id,
                    &UpdateProjectRequest {
                        name: trimmed_name.clone(),
                        root_path: current_dir,
                    },
                )
                .await
            }
            _ => {
                api::create_project(&CreateProjectRequest {
                    name: trimmed_name.clone(),
                    root_path: current_dir,
                })
                .await
            }
        };

        st.submitting.set(false);
        match result {
            Ok(()) => {
                let message = if view == SheetView::EditProject {
                    format!("Saved {trimmed_name}")
                } else {
                    format!("Added {trimmed_name}")
                };
                close_sheet.run(());
                on_toast.run((message, false));
            }
            Err(err) => {
                st.form_error.set(Some(err.to_string()));
            }
        }
    });
}

fn delete_editing_project(st: BrowserState, on_toast: Callback<(String, bool)>) {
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
    st.submitting.set(true);
    st.form_error.set(None);

    spawn_local(async move {
        let result = api::delete_project(&id).await;
        st.submitting.set(false);
        match result {
            Ok(()) => {
                st.set_url_state.update(|state| {
                    if state.project.as_deref() == Some(id.as_str()) {
                        state.project = None;
                    }
                    state.view = SheetView::None;
                    state.edit_project = None;
                    state.dir = None;
                    state.show_hidden = false;
                });
                on_toast.run((format!("Removed {removed_name}"), false));
            }
            Err(err) => {
                st.confirm_delete.set(false);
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
