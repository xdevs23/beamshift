// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use beamshift_contracts::{
    OpenScratchTabRequest, OpenTabRequest, OpenTabResponse, ProjectRecord, RunningVmSummary,
    StopVmResponse, TabSummary, VmCatalogResponse,
};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::api::{self, ClientApiError};
use crate::chat_role::ChatSurfaceRole;
use crate::client_state::{ActiveTabMemory, PersistedManagerTarget, ProjectUiState, SessionsMode};
use crate::float_convert::float_to_u16;
use crate::harness_auth::HarnessAuthCtx;
use crate::harness_consent::HarnessConsentCtx;
use crate::sessions::{SessionEntry, SessionOwner, SessionRequest, SessionTarget};
use crate::shell::PopoverKind;
use crate::switcher::SwitcherDialog;
use crate::url_state::{ChatRouteTarget, Stage, UrlState};

#[derive(Clone, Copy)]
pub struct SessionActionDeps {
    pub url_state: ReadSignal<UrlState>,
    pub set_url_state: WriteSignal<UrlState>,
    pub set_open_popover: WriteSignal<PopoverKind>,
    pub switcher_dialog: RwSignal<Option<SwitcherDialog>>,
    pub all_tabs: ReadSignal<Vec<TabSummary>>,
    pub recent_projects: Memo<Vec<ProjectRecord>>,
    pub set_tabs_rev: WriteSignal<u64>,
    pub set_worktrees_rev: WriteSignal<u64>,
    pub show_toast: Callback<(String, bool)>,
    pub closed_tab_ids: StoredValue<HashSet<String>>,
    pub reattaching_vm_ids: StoredValue<HashSet<String>>,
    pub reattached_projects: RwSignal<HashSet<String>>,
}

fn spawn_session_open(
    deps: SessionActionDeps,
    harness_consent: HarnessConsentCtx,
    harness_auth: HarnessAuthCtx,
    request: SessionRequest,
) {
    deps.set_open_popover.set(PopoverKind::None);
    close_overlays(deps);
    let (cols, rows) = estimate_viewport_size();
    spawn_local(async move {
        match send_session_request(&request, cols, rows).await {
            Ok(opened) => {
                if deps.set_url_state.is_disposed() {
                    return;
                }
                deps.set_url_state
                    .update(|current| match request_owner(&request) {
                        SessionOwner::Project(project_id) => {
                            current.open_project_terminal(project_id, Some(opened.id));
                        }
                        SessionOwner::Scratch => current.open_scratch_terminal(opened.id),
                        SessionOwner::HostLogin => current.open_host_login_terminal(opened.id),
                    });
                close_overlays(deps);
                deps.set_tabs_rev.update(|rev| *rev = rev.wrapping_add(1));
                if matches!(request_owner(&request), SessionOwner::Project(_)) {
                    deps.set_worktrees_rev
                        .update(|rev| *rev = rev.wrapping_add(1));
                }
                deps.show_toast.run((progress_message(&request), false));
            }
            Err(err) => {
                if !deps.set_url_state.is_disposed() {
                    let harness = match &request {
                        SessionRequest::LaunchVm { harness, .. } => harness.clone(),
                        SessionRequest::AttachVm { .. } | SessionRequest::HostShell { .. } => None,
                    };
                    let retry_request = request.clone();
                    let consent_retry_cb = Callback::new(move |()| {
                        spawn_session_open(
                            deps,
                            harness_consent,
                            harness_auth,
                            retry_request.clone(),
                        );
                    });
                    let auth_retry_request = request.clone();
                    let auth_retry_action = Rc::new(move || {
                        spawn_session_open(
                            deps,
                            harness_consent,
                            harness_auth,
                            auth_retry_request.clone(),
                        );
                    });
                    if !harness_consent.handle_consent_required_error(
                        &err,
                        harness,
                        Some(consent_retry_cb),
                    ) && !harness_auth.handle_auth_required_error(
                        &err,
                        None,
                        Some(auth_retry_action),
                    ) {
                        deps.show_toast.run((err.to_string(), true));
                    }
                }
            }
        }
    });
}

pub fn build_open_session_callback(
    deps: SessionActionDeps,
    harness_consent: HarnessConsentCtx,
    harness_auth: HarnessAuthCtx,
) -> Callback<SessionRequest> {
    Callback::new(move |request: SessionRequest| {
        spawn_session_open(deps, harness_consent, harness_auth, request);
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
                    SessionOwner::HostLogin => current.open_host_login_terminal(tab_id),
                });
            close_overlays(deps);
        }
        SessionTarget::DetachedVm(vm_id) => open_session.run(SessionRequest::AttachVm {
            owner: entry.place.owner(),
            vm_id,
        }),
        SessionTarget::Headless(conversation_id) => match entry.place.owner() {
            SessionOwner::Project(project_id) => {
                deps.set_open_popover.set(PopoverKind::None);
                deps.set_url_state.update(|current| {
                    current.open_project_headless_chat(project_id, Some(conversation_id));
                });
                close_overlays(deps);
            }
            SessionOwner::Scratch => {
                deps.set_open_popover.set(PopoverKind::None);
                deps.set_url_state.update(|current| {
                    current.open_scratch_chat_target(ChatRouteTarget::Selected(conversation_id));
                });
                close_overlays(deps);
            }
            SessionOwner::HostLogin => {}
        },
    })
}

pub fn open_project_sessions_in_mode(
    url_state: &mut UrlState,
    project_id: String,
    mode: SessionsMode,
    tabs: &[TabSummary],
) {
    let saved = ProjectUiState::load(&project_id);
    open_project_sessions_with_mode(url_state, project_id, &saved, mode, tabs);
}

pub fn open_project_sessions_in_saved_mode(
    url_state: &mut UrlState,
    project_id: String,
    tabs: &[TabSummary],
) {
    let saved = ProjectUiState::load(&project_id);
    open_project_sessions_with_mode(url_state, project_id, &saved, saved.sessions_mode(), tabs);
}

fn persisted_to_chat_route(target: PersistedManagerTarget) -> ChatRouteTarget {
    match target {
        PersistedManagerTarget::Latest => ChatRouteTarget::Latest,
        PersistedManagerTarget::Selected(cid) => ChatRouteTarget::Selected(cid),
        PersistedManagerTarget::NewChat => ChatRouteTarget::NewChat,
    }
}

fn open_project_sessions_with_mode(
    url_state: &mut UrlState,
    project_id: String,
    saved: &ProjectUiState,
    mode: SessionsMode,
    tabs: &[TabSummary],
) {
    match mode {
        SessionsMode::Terminal => {
            let fallback_tab = saved.pick_tab(tabs, &project_id);
            url_state.open_project_terminal(project_id, fallback_tab);
        }
        SessionsMode::Chat => {
            let saved_target =
                persisted_to_chat_route(saved.chat_target(ChatSurfaceRole::CodingSession));
            url_state.open_project_headless_chat_target(project_id, saved_target);
        }
    }
}

pub fn build_select_project_callback(deps: SessionActionDeps) -> Callback<String> {
    Callback::new(move |project_id: String| {
        deps.set_open_popover.set(PopoverKind::None);
        let saved = ProjectUiState::load(&project_id);
        let stage = saved.stage();
        deps.all_tabs.with_untracked(|tabs| {
            deps.set_url_state.update(|current| match stage {
                Stage::Sessions => {
                    open_project_sessions_with_mode(
                        current,
                        project_id,
                        &saved,
                        saved.sessions_mode(),
                        tabs,
                    );
                }
                Stage::Manager => {
                    let saved_target =
                        persisted_to_chat_route(saved.chat_target(ChatSurfaceRole::Manager));
                    current.open_project_manager_chat(project_id, saved_target);
                }
                Stage::Board | Stage::Supervision => {
                    current.enter_project_stage(project_id, stage);
                }
            });
        });
        close_overlays(deps);
    })
}

pub fn build_close_tab_callback(
    deps: SessionActionDeps,
    harness_auth: HarnessAuthCtx,
) -> Callback<String> {
    Callback::new(move |tab_id: String| {
        if harness_auth.finish_host_login_and_return(&tab_id, true) {
            return;
        }
        let closing = collect_tabs(deps, |tab| tab.id == tab_id);
        let previous_active = active_tab_memories(&closing);
        forget_closed_tabs(deps, &closing);
        spawn_local(async move {
            if let Err(err) = api::close_tab(&tab_id).await {
                remember_reopened_tabs(deps, &closing, previous_active);
                deps.show_toast.run((err.to_string(), true));
            }
        });
    })
}

pub async fn stop_vm_and_cleanup(
    deps: SessionActionDeps,
    vm_id: &str,
    project_id: Option<&str>,
) -> Result<StopVmResponse, ClientApiError> {
    let viewed_scratch_tab = deps
        .url_state
        .with_untracked(|state| state.scratch_tab().map(str::to_owned))
        .filter(|viewed_id| {
            deps.all_tabs.with_untracked(|tabs| {
                tabs.iter()
                    .any(|tab| tab.id == *viewed_id && tab.vm_id.as_deref() == Some(vm_id))
            })
        });
    let closing = collect_tabs(deps, |tab| tab.vm_id.as_deref() == Some(vm_id));
    let response = api::stop_vm(vm_id).await?;
    let message = response.deleted_scratch.as_ref().map_or_else(
        || format!("Stopped VM {vm_id}"),
        |deleted| format!("Stopped {} and deleted {}", deleted.name, deleted.path),
    );
    deps.show_toast.run((message, false));
    forget_closed_tabs(deps, &closing);
    let mut projects_to_clean = HashSet::<String>::new();
    if let Some(pid) = project_id {
        projects_to_clean.extend(std::iter::once(pid.to_owned()));
    }
    if let Some(pid) = deps
        .url_state
        .with_untracked(|state| state.project_id().map(str::to_owned))
    {
        projects_to_clean.extend(std::iter::once(pid));
    }
    for tab in &closing {
        if let Some(pid) = tab.owner.project_id() {
            projects_to_clean.extend(std::iter::once(pid.to_owned()));
        }
    }
    for pid in projects_to_clean {
        ProjectUiState::update(&pid, |state| state.forget_vm(vm_id));
    }
    deps.set_tabs_rev.update(|rev| *rev = rev.wrapping_add(1));
    let still_viewed = viewed_scratch_tab.is_some_and(|viewed_id| {
        deps.url_state
            .with_untracked(|state| state.scratch_tab() == Some(viewed_id.as_str()))
    }) || deps.url_state.with_untracked(|state| {
        state
            .scratch_tab()
            .is_some_and(|current_tab| closing.iter().any(|tab| tab.id == current_tab))
    });
    if still_viewed {
        leave_scratch(deps);
    }
    Ok(response)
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
        spawn_local(async move {
            let result = stop_vm_and_cleanup(deps, &vm_id, None).await;
            set_stopping_vm.set(false);
            deps.set_open_popover.set(PopoverKind::None);
            if let Err(err) = result {
                deps.show_toast.run((err.to_string(), true));
            }
        });
    })
}

pub fn reconcile_url_with_tabs(
    deps: SessionActionDeps,
    harness_auth: HarnessAuthCtx,
    active_project: Option<ProjectRecord>,
) {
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
    if let Some(login_tab) = current.host_login_tab() {
        let alive = deps.all_tabs.with_untracked(|tabs| {
            tabs.iter()
                .any(|tab| tab.id == login_tab && tab.owner.host_login_harness().is_some())
        });
        if !alive && !harness_auth.finish_host_login_and_return(login_tab, false) {
            leave_scratch(deps);
        }
        return;
    }
    let Some(project) = active_project else {
        return;
    };
    let wanted_tab = current.project_tab();
    let saved = ProjectUiState::load(&project.id);
    let tab_valid = deps.all_tabs.with_untracked(|tabs| {
        wanted_tab.is_some_and(|wanted| {
            tabs.iter()
                .any(|tab| tab.id == wanted && tab.owner.project_id() == Some(project.id.as_str()))
        })
    });
    let in_terminal = current.is_terminal_mode();
    if !tab_valid && in_terminal && is_resume_vm_pending(deps, &project.id, &saved) {
        return;
    }
    let fallback = if tab_valid {
        wanted_tab.map(str::to_owned)
    } else if in_terminal {
        deps.all_tabs
            .with_untracked(|tabs| saved.pick_tab(tabs, &project.id))
    } else {
        None
    };
    if wanted_tab != fallback.as_deref() {
        deps.set_url_state
            .update(|state| state.set_project_tab(fallback));
    }
}

pub fn pick_project_tab(tabs: &[TabSummary], project_id: &str) -> Option<String> {
    ProjectUiState::load(project_id).pick_tab(tabs, project_id)
}

pub fn setup_vm_reattach(
    deps: SessionActionDeps,
    harness_auth: HarnessAuthCtx,
    tabs_fresh: RwSignal<bool>,
    vms_fresh: RwSignal<bool>,
    all_vms: ReadSignal<Option<VmCatalogResponse>>,
    active_project: Memo<Option<ProjectRecord>>,
    detached_vms: Memo<Vec<RunningVmSummary>>,
) {
    let _reattach = Effect::new(move |_| {
        if !(tabs_fresh.get() && vms_fresh.get()) {
            return;
        }
        let Some(project_id) =
            active_project.with(|active| active.as_ref().map(|project| project.id.clone()))
        else {
            return;
        };
        let Some(running_vm_ids) = all_vms.with(|catalog| {
            catalog.as_ref().map(|catalog| {
                catalog
                    .running
                    .iter()
                    .map(|vm| vm.id.clone())
                    .collect::<HashSet<String>>()
            })
        }) else {
            return;
        };
        let attached_vm_ids: HashSet<String> = deps
            .all_tabs
            .with(|tabs| tabs.iter().filter_map(|tab| tab.vm_id.clone()).collect());
        deps.reattaching_vm_ids
            .update_value(|pending| pending.retain(|vm_id| !attached_vm_ids.contains(vm_id)));
        let (remembered_vm_ids, resume_vm_id) = ProjectUiState::update(&project_id, |state| {
            state.retain_open_vms(|vm_id| {
                attached_vm_ids.contains(vm_id) || running_vm_ids.contains(vm_id)
            });
            (
                state.open_vm_ids().to_vec(),
                state.last_vm_id().map(str::to_owned),
            )
        });
        let first_pass = deps
            .reattached_projects
            .try_update(|reattached| reattached.insert(project_id.clone()))
            == Some(true);
        if !first_pass {
            return;
        }
        let due: Vec<String> = detached_vms.with(|vms| {
            deps.reattaching_vm_ids.with_value(|pending| {
                vms.iter()
                    .map(|vm| &vm.id)
                    .filter(|vm_id| remembered_vm_ids.contains(vm_id) && !pending.contains(*vm_id))
                    .cloned()
                    .collect()
            })
        });
        deps.reattaching_vm_ids
            .update_value(|pending| pending.extend(due.iter().cloned()));
        for vm_id in due {
            let resumes_terminal = resume_vm_id.as_deref() == Some(vm_id.as_str());
            spawn_local(reattach_vm(
                deps,
                project_id.clone(),
                vm_id,
                resumes_terminal,
            ));
        }
        reconcile_url_with_tabs(deps, harness_auth, active_project.get_untracked());
    });
}

pub fn setup_vanished_vm_tracking(deps: SessionActionDeps, tabs_fresh: RwSignal<bool>) {
    let seen_open_vms = StoredValue::new(HashMap::<String, HashSet<String>>::new());
    let _vanished_vm_tracking = Effect::new(move |_| {
        if !tabs_fresh.get() {
            return;
        }
        let open_vms: HashMap<String, HashSet<String>> =
            deps.reattached_projects.with(|reattached| {
                deps.all_tabs.with(|tabs| {
                    reattached
                        .iter()
                        .map(|project_id| (project_id.clone(), project_vm_ids(tabs, project_id)))
                        .collect()
                })
            });
        let vanished: Vec<(String, String)> = seen_open_vms.with_value(|seen| {
            open_vms
                .iter()
                .flat_map(|(project_id, open)| {
                    seen.get(project_id)
                        .into_iter()
                        .flatten()
                        .filter(|vm_id| !open.contains(*vm_id))
                        .map(|vm_id| (project_id.clone(), vm_id.clone()))
                })
                .collect()
        });
        seen_open_vms.set_value(open_vms);
        for (project_id, vm_id) in vanished {
            ProjectUiState::update(&project_id, |state| state.forget_vm(&vm_id));
        }
    });
}

fn project_vm_ids(tabs: &[TabSummary], project_id: &str) -> HashSet<String> {
    tabs.iter()
        .filter(|tab| tab.owner.project_id() == Some(project_id))
        .filter_map(|tab| tab.vm_id.clone())
        .collect()
}

async fn reattach_vm(
    deps: SessionActionDeps,
    project_id: String,
    vm_id: String,
    resumes_terminal: bool,
) {
    let (cols, rows) = estimate_viewport_size();
    let request = OpenTabRequest::Attach {
        vm_id: vm_id.clone(),
        cols,
        rows,
    };
    match api::open_tab(&project_id, &request).await {
        Ok(opened) => {
            if resumes_terminal && is_awaiting_terminal_tab(deps, &project_id) {
                deps.set_url_state.update(|state| {
                    state.open_project_terminal(project_id, Some(opened.id));
                });
            }
        }
        Err(err) => {
            deps.reattaching_vm_ids
                .update_value(|pending| pending.retain(|pending_id| *pending_id != vm_id));
            if err.is_client_error() {
                ProjectUiState::update(&project_id, |state| state.forget_vm(&vm_id));
            }
            deps.show_toast.run((err.to_string(), true));
        }
    }
    deps.set_tabs_rev.update(|rev| *rev = rev.wrapping_add(1));
}

fn is_awaiting_terminal_tab(deps: SessionActionDeps, project_id: &str) -> bool {
    let (viewing_terminal, wanted_tab) = deps.url_state.with_untracked(|state| {
        (
            state.project_id() == Some(project_id) && state.is_terminal_mode(),
            state.project_tab().map(str::to_owned),
        )
    });
    viewing_terminal
        && wanted_tab.is_none_or(|wanted| {
            deps.all_tabs
                .with_untracked(|tabs| tabs.iter().all(|tab| tab.id != wanted))
        })
}

fn is_resume_vm_pending(deps: SessionActionDeps, project_id: &str, saved: &ProjectUiState) -> bool {
    let Some(vm_id) = saved.last_vm_id() else {
        return false;
    };
    let reattaching = deps
        .reattaching_vm_ids
        .with_value(|pending| pending.contains(vm_id));
    let awaiting_reattach_pass = !deps
        .reattached_projects
        .with_untracked(|reattached| reattached.contains(project_id))
        && saved.open_vm_ids().iter().any(|known| known == vm_id)
        && deps
            .all_tabs
            .with_untracked(|tabs| tabs.iter().all(|tab| tab.vm_id.as_deref() != Some(vm_id)));
    reattaching || awaiting_reattach_pass
}

fn collect_tabs(deps: SessionActionDeps, matches: impl Fn(&TabSummary) -> bool) -> Vec<TabSummary> {
    deps.all_tabs
        .with_untracked(|tabs| tabs.iter().filter(|tab| matches(tab)).cloned().collect())
}

fn active_tab_memories(tabs: &[TabSummary]) -> Vec<(String, ActiveTabMemory)> {
    let mut seen = HashSet::new();
    tabs.iter()
        .filter_map(|tab| tab.owner.project_id())
        .filter(|project_id| seen.insert(*project_id))
        .map(|project_id| {
            (
                project_id.to_owned(),
                ProjectUiState::load(project_id).active_tab_memory(),
            )
        })
        .collect()
}

fn remember_reopened_tabs(
    deps: SessionActionDeps,
    reopened: &[TabSummary],
    previous_active: Vec<(String, ActiveTabMemory)>,
) {
    deps.closed_tab_ids
        .update_value(|ids| ids.retain(|id| reopened.iter().all(|tab| tab.id != *id)));
    for tab in reopened {
        if let (Some(project_id), Some(vm_id)) = (tab.owner.project_id(), &tab.vm_id) {
            ProjectUiState::update(project_id, |state| state.remember_open_vm(vm_id));
        }
    }
    for (project_id, previous) in previous_active {
        ProjectUiState::update(&project_id, |state| state.restore_active_tab(previous));
    }
}

fn forget_closed_tabs(deps: SessionActionDeps, closed: &[TabSummary]) {
    deps.closed_tab_ids
        .update_value(|ids| ids.extend(closed.iter().map(|tab| tab.id.clone())));
    for tab in closed {
        if let Some(project_id) = tab.owner.project_id() {
            ProjectUiState::update(project_id, |state| state.forget_tab(tab));
        }
    }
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
            worktree_id,
            branch,
            create_worktree,
            ..
        } => {
            let payload = OpenTabRequest::Launch {
                entrypoint: entrypoint.clone(),
                worktree_id: worktree_id.clone(),
                branch: branch.clone(),
                create_worktree: *create_worktree,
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
        SessionRequest::LaunchVm {
            owner: SessionOwner::HostLogin,
            ..
        }
        | SessionRequest::AttachVm {
            owner: SessionOwner::HostLogin,
            ..
        } => Err(ClientApiError::RequestBuild),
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
        SessionRequest::HostShell {
            project_id,
            worktree_id,
            branch,
            create_worktree,
            ..
        } => {
            api::open_tab(
                project_id,
                &OpenTabRequest::Local {
                    worktree_id: worktree_id.clone(),
                    branch: branch.clone(),
                    create_worktree: *create_worktree,
                    cols,
                    rows,
                },
            )
            .await
        }
    }
}
