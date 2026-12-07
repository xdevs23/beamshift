// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    OpenScratchTabRequest, OpenTabRequest, OpenTabResponse, ProjectRecord, TabSummary,
};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::api::{self, ClientApiError};
use crate::float_convert::float_to_u16;
use crate::sessions::{SessionEntry, SessionOwner, SessionRequest, SessionTarget};
use crate::shell::PopoverKind;
use crate::switcher::SwitcherDialog;
use crate::url_state::{Stage, UrlState, recall_project_tab};

#[derive(Clone, Copy)]
pub struct SessionActionDeps {
    pub url_state: ReadSignal<UrlState>,
    pub set_url_state: WriteSignal<UrlState>,
    pub set_open_popover: WriteSignal<PopoverKind>,
    pub switcher_dialog: RwSignal<Option<SwitcherDialog>>,
    pub all_tabs: ReadSignal<Vec<TabSummary>>,
    pub recent_projects: Memo<Vec<ProjectRecord>>,
    pub set_tabs_rev: WriteSignal<u64>,
    pub show_toast: Callback<(String, bool)>,
}

pub fn build_open_session_callback(deps: SessionActionDeps) -> Callback<SessionRequest> {
    Callback::new(move |request: SessionRequest| {
        deps.set_open_popover.set(PopoverKind::None);
        close_overlays(deps);
        let (cols, rows) = estimate_viewport_size();
        spawn_local(async move {
            match send_session_request(&request, cols, rows).await {
                Ok(opened) => {
                    deps.set_url_state
                        .update(|current| match request_owner(&request) {
                            SessionOwner::Project(project_id) => {
                                current.open_project_terminal(project_id, Some(opened.id));
                            }
                            SessionOwner::Scratch => current.open_scratch_terminal(opened.id),
                        });
                    close_overlays(deps);
                    deps.set_tabs_rev.update(|rev| *rev = rev.wrapping_add(1));
                    deps.show_toast.run((progress_message(&request), false));
                }
                Err(err) => deps.show_toast.run((err.to_string(), true)),
            }
        });
    })
}

pub fn build_select_session_callback(
    deps: SessionActionDeps,
    open_session: Callback<SessionRequest>,
) -> Callback<SessionEntry> {
    Callback::new(move |entry: SessionEntry| match entry.target {
        SessionTarget::Tab(tab_id) => {
            deps.set_open_popover.set(PopoverKind::None);
            deps.set_url_state
                .update(|current| match entry.place.owner() {
                    SessionOwner::Project(project_id) => {
                        current.open_project_terminal(project_id, Some(tab_id));
                    }
                    SessionOwner::Scratch => current.open_scratch_terminal(tab_id),
                });
            close_overlays(deps);
        }
        SessionTarget::DetachedVm(vm_id) => open_session.run(SessionRequest::AttachVm {
            owner: entry.place.owner(),
            vm_id,
        }),
    })
}

pub fn build_select_project_callback(deps: SessionActionDeps) -> Callback<String> {
    Callback::new(move |project_id: String| {
        deps.set_open_popover.set(PopoverKind::None);
        let in_terminal = deps
            .url_state
            .with_untracked(|state| state.stage() == Stage::Terminal);
        let tab = in_terminal
            .then(|| {
                deps.all_tabs
                    .with_untracked(|tabs| pick_project_tab(tabs, &project_id))
            })
            .flatten();
        deps.set_url_state.update(|current| {
            current.switch_project(Some(project_id));
            current.set_project_tab(tab);
        });
        close_overlays(deps);
    })
}

pub fn build_stop_vm_callback(
    deps: SessionActionDeps,
    stopping_vm: ReadSignal<bool>,
    set_stopping_vm: WriteSignal<bool>,
) -> Callback<String> {
    Callback::new(move |vm_id: String| {
        if stopping_vm.get_untracked() {
            return;
        }
        set_stopping_vm.set(true);
        let viewed_scratch_tab = deps
            .url_state
            .with_untracked(|state| state.scratch_tab().map(str::to_owned))
            .filter(|viewed_id| {
                deps.all_tabs.with_untracked(|tabs| {
                    tabs.iter().any(|tab| {
                        tab.id == *viewed_id && tab.vm_id.as_deref() == Some(vm_id.as_str())
                    })
                })
            });
        spawn_local(async move {
            let result = api::stop_vm(&vm_id).await;
            set_stopping_vm.set(false);
            deps.set_open_popover.set(PopoverKind::None);
            match result {
                Ok(response) => {
                    let message = response.deleted_scratch.map_or_else(
                        || format!("Stopped VM {vm_id}"),
                        |deleted| format!("Stopped {} and deleted {}", deleted.name, deleted.path),
                    );
                    deps.show_toast.run((message, false));
                    let still_viewed = viewed_scratch_tab.is_some_and(|viewed_id| {
                        deps.url_state
                            .with_untracked(|state| state.scratch_tab() == Some(&viewed_id))
                    });
                    if still_viewed {
                        leave_scratch(deps);
                    }
                }
                Err(err) => deps.show_toast.run((err.to_string(), true)),
            }
        });
    })
}

pub fn reconcile_url_with_tabs(deps: SessionActionDeps, active_project: Option<ProjectRecord>) {
    let current = deps.url_state.get_untracked();
    if let Some(scratch_tab) = current.scratch_tab() {
        let alive = deps.all_tabs.with_untracked(|tabs| {
            tabs.iter()
                .any(|tab| tab.id == scratch_tab && tab.owner.scratch().is_some())
        });
        if !alive {
            leave_scratch(deps);
        }
        return;
    }
    let Some(project) = active_project else {
        return;
    };
    let wanted_tab = current.project_tab();
    let fallback = deps.all_tabs.with_untracked(|tabs| {
        let tab_valid = wanted_tab.is_some_and(|wanted| {
            tabs.iter()
                .any(|tab| tab.id == wanted && tab.owner.project_id() == Some(project.id.as_str()))
        });
        if tab_valid {
            wanted_tab.map(str::to_owned)
        } else if current.stage() == Stage::Terminal {
            pick_project_tab(tabs, &project.id)
        } else {
            None
        }
    });
    if wanted_tab != fallback.as_deref() {
        deps.set_url_state
            .update(|state| state.set_project_tab(fallback));
    }
}

pub fn pick_project_tab(tabs: &[TabSummary], project_id: &str) -> Option<String> {
    let mut project_tabs = tabs
        .iter()
        .filter(|tab| tab.owner.project_id() == Some(project_id));
    recall_project_tab(project_id)
        .filter(|remembered| project_tabs.clone().any(|tab| tab.id == *remembered))
        .or_else(|| project_tabs.next_back().map(|tab| tab.id.clone()))
}

pub fn estimate_viewport_size() -> (u16, u16) {
    let Some(window) = web_sys::window() else {
        return (120, 34);
    };
    let width = window
        .inner_width()
        .ok()
        .and_then(|val| val.as_f64())
        .unwrap_or(1200.0);
    let height = window
        .inner_height()
        .ok()
        .and_then(|val| val.as_f64())
        .unwrap_or(800.0);
    let usable_w = (width - 48.0).max(320.0);
    let usable_h = (height - 158.0).max(180.0);
    let cols = float_to_u16(usable_w / 7.0).clamp(40, 300);
    let rows = float_to_u16(usable_h / 18.0).clamp(12, 120);
    (cols, rows)
}

fn leave_scratch(deps: SessionActionDeps) {
    let fallback_project = deps
        .recent_projects
        .with_untracked(|projects| projects.first().map(|project| project.id.clone()));
    let tab = fallback_project.as_deref().and_then(|project_id| {
        deps.all_tabs
            .with_untracked(|tabs| pick_project_tab(tabs, project_id))
    });
    deps.set_url_state.update(|current| {
        if let Some(project_id) = fallback_project {
            current.open_project_terminal(project_id, tab);
        } else {
            current.switch_project(None);
        }
    });
}

fn close_overlays(deps: SessionActionDeps) {
    deps.set_url_state.update(UrlState::close_sheet);
    deps.switcher_dialog.set(None);
}

fn request_owner(request: &SessionRequest) -> SessionOwner {
    match request {
        SessionRequest::LaunchVm { owner, .. } | SessionRequest::AttachVm { owner, .. } => {
            owner.clone()
        }
        SessionRequest::HostShell { project_id, .. } => SessionOwner::Project(project_id.clone()),
    }
}

fn progress_message(request: &SessionRequest) -> String {
    match request {
        SessionRequest::LaunchVm { label, .. } => format!("Starting {label}…"),
        SessionRequest::AttachVm { vm_id, .. } => format!("Attaching {vm_id}…"),
        SessionRequest::HostShell { label, .. } => format!("Opening {label}…"),
    }
}

async fn send_session_request(
    request: &SessionRequest,
    cols: u16,
    rows: u16,
) -> Result<OpenTabResponse, ClientApiError> {
    match request {
        SessionRequest::LaunchVm {
            owner: SessionOwner::Project(project_id),
            entrypoint,
            ..
        } => {
            let payload = OpenTabRequest::Launch {
                entrypoint: entrypoint.clone(),
                cols,
                rows,
            };
            api::open_tab(project_id, &payload).await
        }
        SessionRequest::LaunchVm {
            owner: SessionOwner::Scratch,
            entrypoint,
            ..
        } => {
            let payload = OpenScratchTabRequest::Launch {
                entrypoint: entrypoint.clone(),
                cols,
                rows,
            };
            api::open_scratch_tab(&payload).await
        }
        SessionRequest::AttachVm {
            owner: SessionOwner::Project(project_id),
            vm_id,
        } => {
            let payload = OpenTabRequest::Attach {
                vm_id: vm_id.clone(),
                cols,
                rows,
            };
            api::open_tab(project_id, &payload).await
        }
        SessionRequest::AttachVm {
            owner: SessionOwner::Scratch,
            vm_id,
        } => {
            let payload = OpenScratchTabRequest::Attach {
                vm_id: vm_id.clone(),
                cols,
                rows,
            };
            api::open_scratch_tab(&payload).await
        }
        SessionRequest::HostShell { project_id, .. } => {
            api::open_tab(project_id, &OpenTabRequest::Local { cols, rows }).await
        }
    }
}
