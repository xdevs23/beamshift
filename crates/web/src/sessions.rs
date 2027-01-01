// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::rc::Rc;

use beamshift_contracts::{
    AgentSessionStatusWire, HarnessId, HeadlessSessionSummary, ProjectRecord,
    ProjectWorktreeRecord, RunningVmSummary, ScratchSummary, TabKindWire, TabOwnerWire,
    TabStateWire, TabSummary,
};
use leptos::prelude::*;
use wasm_bindgen::JsValue;

use crate::float_convert::float_to_u32;
use crate::project_display::{
    find_tab_worktree_branch, find_worktree_for_path, is_managed_git, project_subtitle,
    supports_managed_worktrees, worktree_branch_label,
};
use crate::timer::BrowserTimer;

const SECS_PER_MINUTE: u64 = 60;
const MINUTES_PER_HOUR: u64 = 60;
const MILLIS_PER_SEC: u32 = 1_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Workspace {
    Empty,
    Project(ProjectRecord),
    HomeTerminal,
    Scratch,
    HostLogin,
}

impl Workspace {
    pub fn owns_tab(&self, tab: &TabSummary) -> bool {
        match self {
            Self::Empty => false,
            Self::Project(project) => tab.owner.project_id() == Some(project.id.as_str()),
            Self::HomeTerminal => tab.owner.is_home_terminal(),
            Self::Scratch => tab.owner.scratch().is_some(),
            Self::HostLogin => tab.owner.host_login_harness().is_some(),
        }
    }

    pub fn owns_vm(&self, vm: &RunningVmSummary, worktrees: &[ProjectWorktreeRecord]) -> bool {
        match self {
            Self::Empty | Self::HomeTerminal | Self::HostLogin => false,
            Self::Project(project) => {
                if vm.scratch.is_some() {
                    return false;
                }
                let Some(path) = vm
                    .project_path
                    .as_deref()
                    .map(str::trim)
                    .filter(|path| !path.is_empty())
                else {
                    return false;
                };
                if is_managed_git(project) {
                    return find_worktree_for_path(worktrees, path).is_some();
                }
                path == project.root_path
                    || (supports_managed_worktrees(project)
                        && find_worktree_for_path(worktrees, path).is_some())
            }
            Self::Scratch => vm.scratch.is_some(),
        }
    }

    pub fn session_owner(&self) -> Option<SessionOwner> {
        match self {
            Self::Empty | Self::HostLogin => None,
            Self::Project(project) => Some(SessionOwner::Project(project.id.clone())),
            Self::HomeTerminal => Some(SessionOwner::HomeTerminal),
            Self::Scratch => Some(SessionOwner::Scratch),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionOwner {
    Project(String),
    HomeTerminal,
    Scratch,
    HostLogin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionRequest {
    LaunchVm {
        owner: SessionOwner,
        entrypoint: Option<String>,
        harness: Option<HarnessId>,
        label: String,
        worktree_id: Option<String>,
        branch: Option<String>,
        create_worktree: bool,
    },
    AttachVm {
        owner: SessionOwner,
        vm_id: String,
    },
    HostShell {
        project_id: String,
        label: String,
        worktree_id: Option<String>,
        branch: Option<String>,
        create_worktree: bool,
    },
    HomeTerminal {
        label: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionTarget {
    Tab(String),
    DetachedVm(String),
    Headless(i64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionPlace {
    Project(ProjectRecord),
    HomeTerminal { workdir: Option<String> },
    Scratch(ScratchSummary),
    HostLogin { harness: HarnessId },
}

impl SessionPlace {
    pub fn owner(&self) -> SessionOwner {
        match self {
            Self::Project(project) => SessionOwner::Project(project.id.clone()),
            Self::HomeTerminal { .. } => SessionOwner::HomeTerminal,
            Self::Scratch(_) => SessionOwner::Scratch,
            Self::HostLogin { .. } => SessionOwner::HostLogin,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionStatus {
    Live,
    Booting,
    Ended,
}

impl SessionStatus {
    pub const fn is_running(self) -> bool {
        match self {
            Self::Live | Self::Booting => true,
            Self::Ended => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionRuntime {
    Vm,
    Host,
    Headless,
}

impl SessionRuntime {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Vm => "vm",
            Self::Host => "host",
            Self::Headless => "headless",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionEntry {
    pub target: SessionTarget,
    pub place: SessionPlace,
    pub harness: Option<String>,
    pub runtime: SessionRuntime,
    pub status: SessionStatus,
    pub branch: Option<String>,
    pub title: Option<String>,
    pub uptime_secs: Option<u64>,
}

impl SessionEntry {
    pub fn label(&self) -> String {
        match self.harness.as_deref().filter(|h| !h.is_empty()) {
            Some(harness) => format!("{harness} · {}", self.runtime.label()),
            None => self.runtime.label().to_owned(),
        }
    }

    pub fn is_scratch(&self) -> bool {
        matches!(self.place, SessionPlace::Scratch(_))
    }

    pub fn matches_query(&self, query: &str) -> bool {
        let (place_name, subtitle) = match &self.place {
            SessionPlace::Project(project) => (
                project.name.as_str(),
                project_subtitle(project).as_str().to_owned(),
            ),
            SessionPlace::HomeTerminal { workdir } => {
                ("Home", workdir.clone().unwrap_or_else(|| String::from("~")))
            }
            SessionPlace::Scratch(scratch) => (scratch.name.as_str(), scratch.path.clone()),
            SessionPlace::HostLogin { harness } => (harness.as_str(), String::from("Host login")),
        };
        let label = self.label();
        [place_name, label.as_str(), subtitle.as_str()]
            .iter()
            .any(|text| text.to_lowercase().contains(query))
            || self
                .branch
                .as_deref()
                .is_some_and(|branch| branch.to_lowercase().contains(query))
            || self
                .title
                .as_deref()
                .is_some_and(|title| title.to_lowercase().contains(query))
    }
}

pub fn current_unix_secs() -> u64 {
    u64::from(float_to_u32(
        js_sys::Date::now() / f64::from(MILLIS_PER_SEC),
    ))
}

pub fn is_vm_detached(vm: &RunningVmSummary, tabs: &[TabSummary]) -> bool {
    !vm.is_headless_entrypoint()
        && !tabs
            .iter()
            .any(|tab| tab.vm_id.as_deref() == Some(vm.id.as_str()))
}

pub fn collect_sessions(
    tabs: &[TabSummary],
    vms: &[RunningVmSummary],
    headless_sessions: &[HeadlessSessionSummary],
    projects: &[ProjectRecord],
    worktrees_by_project: &HashMap<String, Vec<ProjectWorktreeRecord>>,
    now_secs: u64,
) -> Vec<SessionEntry> {
    let open = tabs
        .iter()
        .filter_map(|tab| tab_entry(tab, vms, projects, worktrees_by_project, now_secs));
    let detached = vms
        .iter()
        .filter(|vm| is_vm_detached(vm, tabs))
        .filter_map(|vm| detached_vm_entry(vm, projects, worktrees_by_project));
    let headless = headless_sessions
        .iter()
        .filter_map(|session| headless_session_entry(session, projects));
    let mut entries: Vec<SessionEntry> = open.chain(detached).chain(headless).collect();
    entries.sort_by(compare_most_recent_first);
    entries
}

pub fn format_uptime(secs: u64) -> String {
    let minutes = secs / SECS_PER_MINUTE;
    let hours = minutes / MINUTES_PER_HOUR;
    match (hours, minutes) {
        (0, 0) => String::from("now"),
        (0, _) => format!("{minutes}m"),
        _ => format!("{hours}h {:02}m", minutes % MINUTES_PER_HOUR),
    }
}

struct MinuteClock {
    timer: Option<BrowserTimer>,
}

pub fn use_minute_clock() -> ReadSignal<u64> {
    let (now_secs, set_now_secs) = signal(current_unix_secs());
    if let Some(window) = web_sys::window() {
        let clock = Rc::new(RefCell::new(MinuteClock { timer: None }));
        let delay_ms =
            i32::try_from(SECS_PER_MINUTE * u64::from(MILLIS_PER_SEC)).unwrap_or(i32::MAX);
        let on_tick = move |state: &Rc<RefCell<MinuteClock>>| {
            if set_now_secs.try_set(current_unix_secs()).is_none() {
                return;
            }
            if let Some(timer) = state.borrow_mut().timer.as_mut()
                && let Err(err) = timer.arm(delay_ms)
            {
                web_sys::console::warn_2(&"minute clock timer failed".into(), &err);
            }
        };
        let timer = BrowserTimer::new(
            &window,
            &Rc::downgrade(&clock),
            |state| state.timer.as_mut(),
            on_tick,
        );
        clock.borrow_mut().timer = Some(timer);
        if let Some(timer) = clock.borrow_mut().timer.as_mut()
            && let Err(err) = timer.arm(delay_ms)
        {
            web_sys::console::warn_2(&"minute clock timer failed".into(), &err);
        }
        let holder = StoredValue::new_local(clock);
        on_cleanup(move || {
            holder.with_value(|clock| {
                if let Some(mut timer) = clock.borrow_mut().timer.take() {
                    timer.cancel();
                }
            });
        });
    }
    now_secs
}

pub fn format_relative_age(timestamp_ms: i64, now_secs: u64) -> String {
    let Ok(created_ms) = u64::try_from(timestamp_ms) else {
        return String::from("—");
    };
    if created_ms == 0 {
        return String::from("—");
    }
    let created_secs = created_ms / u64::from(MILLIS_PER_SEC);
    let (Ok(created_u32), Ok(now_u32)) = (u32::try_from(created_secs), u32::try_from(now_secs))
    else {
        return String::from("—");
    };
    let elapsed = now_secs.saturating_sub(created_secs);
    let minutes = elapsed / SECS_PER_MINUTE;
    let hours = minutes / MINUTES_PER_HOUR;
    if minutes == 0 {
        return String::from("Just now");
    }
    if hours == 0 {
        return format!("{minutes}m ago");
    }
    let ms = f64::from(MILLIS_PER_SEC);
    let created_date = js_sys::Date::new(&JsValue::from_f64(f64::from(created_u32) * ms));
    let cutoff_date = js_sys::Date::new(&JsValue::from_f64(f64::from(now_u32) * ms));
    let cutoff_ms = cutoff_date.set_date(cutoff_date.get_date().saturating_sub(1));
    if created_date.get_time() > cutoff_ms {
        return format!("{hours}h ago");
    }
    js_sys::Intl::DateTimeFormat::new(&js_sys::Array::new(), &js_sys::Object::new())
        .format()
        .call1(&JsValue::NULL, &created_date)
        .ok()
        .and_then(|value| value.as_string())
        .unwrap_or_else(|| String::from("—"))
}

fn tab_entry(
    tab: &TabSummary,
    vms: &[RunningVmSummary],
    projects: &[ProjectRecord],
    worktrees_by_project: &HashMap<String, Vec<ProjectWorktreeRecord>>,
    now_secs: u64,
) -> Option<SessionEntry> {
    let place = match &tab.owner {
        TabOwnerWire::HomeTerminal => SessionPlace::HomeTerminal {
            workdir: tab.workdir.clone(),
        },
        TabOwnerWire::Scratch(scratch) => SessionPlace::Scratch(scratch.clone()),
        TabOwnerWire::HostLogin { harness } => SessionPlace::HostLogin {
            harness: harness.clone(),
        },
        TabOwnerWire::Project { project_id } => SessionPlace::Project(
            projects
                .iter()
                .find(|project| project.id == *project_id)?
                .clone(),
        ),
        TabOwnerWire::Unknown => return None,
    };
    let vm = tab
        .vm_id
        .as_deref()
        .and_then(|vm_id| vms.iter().find(|vm| vm.id == vm_id));
    let runtime = if tab.kind == TabKindWire::Local {
        SessionRuntime::Host
    } else {
        SessionRuntime::Vm
    };
    let harness = Some(
        tab.entrypoint
            .clone()
            .or_else(|| vm.and_then(|vm| vm.entrypoint.clone()))
            .unwrap_or_else(|| tab.label.clone()),
    );
    let status = match tab.state {
        TabStateWire::Running => SessionStatus::Live,
        TabStateWire::Booting => SessionStatus::Booting,
        TabStateWire::Exited { .. } | TabStateWire::Unknown => SessionStatus::Ended,
    };
    let branch = match &place {
        SessionPlace::Project(project) if supports_managed_worktrees(project) => {
            worktrees_by_project
                .get(&project.id)
                .and_then(|list| find_tab_worktree_branch(tab, vms, list))
        }
        SessionPlace::Project(_)
        | SessionPlace::HomeTerminal { .. }
        | SessionPlace::Scratch(_)
        | SessionPlace::HostLogin { .. } => None,
    };
    let tab_age = u64::try_from(tab.created_at / i64::from(MILLIS_PER_SEC))
        .ok()
        .map(|created_secs| now_secs.saturating_sub(created_secs));
    Some(SessionEntry {
        target: SessionTarget::Tab(tab.id.clone()),
        place,
        harness,
        runtime,
        status,
        branch,
        title: None,
        uptime_secs: vm.and_then(|vm| vm.uptime_secs).or(tab_age),
    })
}

fn detached_vm_entry(
    vm: &RunningVmSummary,
    projects: &[ProjectRecord],
    worktrees_by_project: &HashMap<String, Vec<ProjectWorktreeRecord>>,
) -> Option<SessionEntry> {
    let (place, branch) = if let Some(scratch) = &vm.scratch {
        (SessionPlace::Scratch(scratch.clone()), None)
    } else {
        let path = vm
            .project_path
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())?;
        if let Some(project) = projects
            .iter()
            .find(|project| !is_managed_git(project) && project.root_path == path)
        {
            (SessionPlace::Project(project.clone()), None)
        } else {
            let (project, worktree) = projects
                .iter()
                .filter(|project| supports_managed_worktrees(project))
                .find_map(|project| {
                    let list = worktrees_by_project.get(&project.id)?;
                    let wt = find_worktree_for_path(list, path)?;
                    Some((project.clone(), wt))
                })?;
            let branch = Some(worktree_branch_label(worktree))
                .filter(|label| !label.is_empty())
                .map(str::to_owned);
            (SessionPlace::Project(project), branch)
        }
    };
    Some(SessionEntry {
        target: SessionTarget::DetachedVm(vm.id.clone()),
        place,
        harness: Some(
            vm.entrypoint
                .clone()
                .unwrap_or_else(|| String::from("shell")),
        ),
        runtime: SessionRuntime::Vm,
        status: SessionStatus::Live,
        branch,
        title: None,
        uptime_secs: vm.uptime_secs,
    })
}

fn headless_session_entry(
    session: &HeadlessSessionSummary,
    projects: &[ProjectRecord],
) -> Option<SessionEntry> {
    let place = match (&session.project_id, &session.scratch) {
        (Some(project_id), _) => SessionPlace::Project(
            projects
                .iter()
                .find(|project| project.id == *project_id)?
                .clone(),
        ),
        (None, Some(scratch)) => SessionPlace::Scratch(scratch.clone()),
        (None, None) => return None,
    };
    let status = match session.status {
        AgentSessionStatusWire::Booting => SessionStatus::Booting,
        AgentSessionStatusWire::Running | AgentSessionStatusWire::Idle => SessionStatus::Live,
        AgentSessionStatusWire::Unknown => SessionStatus::Ended,
    };
    Some(SessionEntry {
        target: SessionTarget::Headless(session.conversation_id),
        place,
        harness: session.harness.as_ref().map(|h| h.as_str().to_owned()),
        runtime: SessionRuntime::Headless,
        status,
        branch: session.worktree_branch.clone(),
        title: session.title.clone(),
        uptime_secs: session.uptime_secs,
    })
}

fn compare_most_recent_first(left: &SessionEntry, right: &SessionEntry) -> Ordering {
    match (left.uptime_secs, right.uptime_secs) {
        (Some(left_secs), Some(right_secs)) => left_secs.cmp(&right_secs),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
    .then_with(|| compare_target(&left.target, &right.target))
}

const fn target_rank(target: &SessionTarget) -> u8 {
    match target {
        SessionTarget::Tab(_) => 0,
        SessionTarget::DetachedVm(_) => 1,
        SessionTarget::Headless(_) => 2,
    }
}

fn compare_target(left: &SessionTarget, right: &SessionTarget) -> Ordering {
    target_rank(left)
        .cmp(&target_rank(right))
        .then_with(|| match (left, right) {
            (SessionTarget::Tab(a), SessionTarget::Tab(b))
            | (SessionTarget::DetachedVm(a), SessionTarget::DetachedVm(b)) => a.cmp(b),
            (SessionTarget::Headless(left_conv), SessionTarget::Headless(right_conv)) => {
                left_conv.cmp(right_conv)
            }
            _ => Ordering::Equal,
        })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use beamshift_contracts::{
        AgentSessionStatusWire, HarnessId, HeadlessSessionSummary, InvalidHarnessId, ProjectRecord,
        ProjectSourceKindWire, RunningVmSummary, TabKindWire, TabOwnerWire, TabStateWire,
        TabSummary,
    };

    use super::{SessionRuntime, SessionStatus, SessionTarget, collect_sessions};

    fn sample_project(id: &str, name: &str, root_path: &str) -> ProjectRecord {
        ProjectRecord {
            id: id.to_owned(),
            name: name.to_owned(),
            root_path: root_path.to_owned(),
            source_kind: ProjectSourceKindWire::Local,
            remote_url: None,
            git_backed: false,
            has_managed_files: false,
            created_at: 1_000,
            updated_at: 1_000,
        }
    }

    #[test]
    fn collect_sessions_merges_tabs_detached_vms_and_headless_sessions()
    -> Result<(), InvalidHarnessId> {
        let projects = vec![
            sample_project("proj-a", "Alpha", "/work/alpha"),
            sample_project("proj-b", "Beta", "/work/beta"),
        ];
        let tabs = vec![TabSummary {
            id: String::from("tab-1"),
            owner: TabOwnerWire::Project {
                project_id: String::from("proj-a"),
            },
            kind: TabKindWire::Vm,
            label: String::from("claude"),
            entrypoint: Some(String::from("claude")),
            vm_id: Some(String::from("vm-1")),
            workdir: Some(String::from("/work/alpha")),
            title: None,
            state: TabStateWire::Running,
            created_at: 9_900_000,
        }];
        let vms = vec![
            RunningVmSummary {
                id: String::from("vm-1"),
                project_path: Some(String::from("/work/alpha")),
                entrypoint: Some(String::from("claude")),
                uptime_secs: Some(120),
                scratch: None,
            },
            RunningVmSummary {
                id: String::from("vm-detached"),
                project_path: Some(String::from("/work/beta")),
                entrypoint: Some(String::from("codex")),
                uptime_secs: Some(60),
                scratch: None,
            },
        ];
        let headless = vec![
            HeadlessSessionSummary {
                conversation_id: 42,
                project_id: Some(String::from("proj-a")),
                scratch: None,
                title: Some(String::from("Refactor switcher")),
                harness: Some(HarnessId::parse("codex")?),
                worktree_branch: Some(String::from("feat/switcher")),
                task_id: None,
                task_key: None,
                status: AgentSessionStatusWire::Running,
                uptime_secs: Some(30),
                updated_at: 9_970_000,
            },
            HeadlessSessionSummary {
                conversation_id: 43,
                project_id: Some(String::from("proj-b")),
                scratch: None,
                title: None,
                harness: None,
                worktree_branch: None,
                task_id: None,
                task_key: None,
                status: AgentSessionStatusWire::Booting,
                uptime_secs: None,
                updated_at: 9_990_000,
            },
            HeadlessSessionSummary {
                conversation_id: 44,
                project_id: Some(String::from("proj-b")),
                scratch: None,
                title: Some(String::from("Warm idle")),
                harness: Some(HarnessId::parse("pi")?),
                worktree_branch: None,
                task_id: None,
                task_key: None,
                status: AgentSessionStatusWire::Idle,
                uptime_secs: Some(200),
                updated_at: 9_800_000,
            },
            HeadlessSessionSummary {
                conversation_id: 45,
                project_id: Some(String::from("proj-b")),
                scratch: None,
                title: None,
                harness: Some(HarnessId::parse("pi")?),
                worktree_branch: None,
                task_id: None,
                task_key: None,
                status: AgentSessionStatusWire::Unknown,
                uptime_secs: Some(300),
                updated_at: 9_700_000,
            },
            HeadlessSessionSummary {
                conversation_id: 46,
                project_id: None,
                scratch: Some(beamshift_contracts::ScratchSummary {
                    name: String::from("scratch-2026-01"),
                    path: String::from("/tmp/beamshift-scratch/scratch-2026-01"),
                    has_files: false,
                }),
                title: Some(String::from("Scratch probe")),
                harness: Some(HarnessId::parse("pi")?),
                worktree_branch: None,
                task_id: None,
                task_key: None,
                status: AgentSessionStatusWire::Running,
                uptime_secs: Some(15),
                updated_at: 9_985_000,
            },
            HeadlessSessionSummary {
                conversation_id: 99,
                project_id: Some(String::from("proj-missing")),
                scratch: None,
                title: Some(String::from("Orphaned")),
                harness: Some(HarnessId::parse("codex")?),
                worktree_branch: None,
                task_id: None,
                task_key: None,
                status: AgentSessionStatusWire::Running,
                uptime_secs: Some(5),
                updated_at: 9_995_000,
            },
        ];

        let entries = collect_sessions(&tabs, &vms, &headless, &projects, &HashMap::new(), 10_000);
        assert_eq!(entries.len(), 7);

        assert_eq!(entries[0].target, SessionTarget::Headless(46));
        assert!(entries[0].is_scratch());
        assert_eq!(entries[0].title.as_deref(), Some("Scratch probe"));

        assert_eq!(entries[1].target, SessionTarget::Headless(42));
        assert_eq!(entries[1].status, SessionStatus::Live);
        assert_eq!(entries[1].label(), "codex · headless");
        assert_eq!(entries[1].title.as_deref(), Some("Refactor switcher"));
        assert_eq!(entries[1].branch.as_deref(), Some("feat/switcher"));
        assert!(entries[1].matches_query("refactor switcher"));
        assert!(entries[1].matches_query("headless"));
        assert!(entries[1].matches_query("codex"));
        assert!(entries[1].matches_query("feat/switcher"));
        assert!(entries[1].matches_query("alpha"));
        assert!(!entries[1].matches_query("beta"));

        assert_eq!(
            entries[2].target,
            SessionTarget::DetachedVm(String::from("vm-detached"))
        );
        assert_eq!(entries[3].target, SessionTarget::Tab(String::from("tab-1")));
        assert_eq!(entries[4].target, SessionTarget::Headless(44));
        assert_eq!(entries[4].status, SessionStatus::Live);
        assert_eq!(entries[5].target, SessionTarget::Headless(45));
        assert_eq!(entries[5].status, SessionStatus::Ended);

        assert_eq!(entries[6].target, SessionTarget::Headless(43));
        assert_eq!(entries[6].status, SessionStatus::Booting);
        assert_eq!(entries[6].uptime_secs, None);
        assert_eq!(entries[6].runtime, SessionRuntime::Headless);
        assert_eq!(entries[6].label(), "headless");
        Ok(())
    }

    #[test]
    fn collect_sessions_never_classifies_headless_entrypoint_vm_as_detached_terminal()
    -> Result<(), InvalidHarnessId> {
        let projects = vec![sample_project("proj-a", "Alpha", "/work/alpha")];
        let vms = vec![
            RunningVmSummary {
                id: String::from("vm-agentd-short"),
                project_path: Some(String::from("/work/alpha")),
                entrypoint: Some(String::from("beamshift-agentd")),
                uptime_secs: Some(10),
                scratch: None,
            },
            RunningVmSummary {
                id: String::from("vm-agentd-store-path"),
                project_path: Some(String::from("/work/alpha")),
                entrypoint: Some(String::from(
                    "/nix/store/0123456789abcdef-beamshift-agentd/bin/beamshift-agentd",
                )),
                uptime_secs: Some(12),
                scratch: None,
            },
            RunningVmSummary {
                id: String::from("vm-terminal-shell"),
                project_path: Some(String::from("/work/alpha")),
                entrypoint: Some(String::from("beamshift-agentic-vm")),
                uptime_secs: Some(25),
                scratch: None,
            },
        ];
        let headless = vec![HeadlessSessionSummary {
            conversation_id: 77,
            project_id: Some(String::from("proj-a")),
            scratch: None,
            title: Some(String::from("Stopping headless session")),
            harness: Some(HarnessId::parse("codex")?),
            worktree_branch: None,
            task_id: None,
            task_key: None,
            status: AgentSessionStatusWire::Unknown,
            uptime_secs: Some(10),
            updated_at: 9_990_000,
        }];

        assert!(!super::is_vm_detached(&vms[0], &[]));
        assert!(!super::is_vm_detached(&vms[1], &[]));
        assert!(super::is_vm_detached(&vms[2], &[]));

        let entries = collect_sessions(&[], &vms, &headless, &projects, &HashMap::new(), 10_000);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].target, SessionTarget::Headless(77));
        assert_eq!(entries[0].runtime, SessionRuntime::Headless);
        assert_eq!(
            entries[1].target,
            SessionTarget::DetachedVm(String::from("vm-terminal-shell"))
        );
        assert_eq!(entries[1].runtime, SessionRuntime::Vm);
        Ok(())
    }

    #[test]
    fn collect_sessions_includes_home_terminal_without_explicit_project() {
        let home_tab = TabSummary {
            id: String::from("tab-home-1"),
            owner: TabOwnerWire::HomeTerminal,
            kind: TabKindWire::Local,
            label: String::from("zsh"),
            entrypoint: None,
            vm_id: None,
            workdir: Some(String::from("/home/tester")),
            title: None,
            state: TabStateWire::Running,
            created_at: 9_950_000,
        };
        assert!(super::Workspace::HomeTerminal.owns_tab(&home_tab));
        assert!(
            !super::Workspace::Project(sample_project("proj-a", "Alpha", "/work/alpha"))
                .owns_tab(&home_tab)
        );
        assert!(!super::Workspace::Scratch.owns_tab(&home_tab));

        let entries = collect_sessions(&[home_tab], &[], &[], &[], &HashMap::new(), 10_000);
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].target,
            SessionTarget::Tab(String::from("tab-home-1"))
        );
        assert_eq!(
            entries[0].place,
            super::SessionPlace::HomeTerminal {
                workdir: Some(String::from("/home/tester")),
            }
        );
        assert_eq!(entries[0].runtime, SessionRuntime::Host);
        assert_eq!(entries[0].label(), "zsh · host");
        assert!(entries[0].matches_query("home"));
        assert!(entries[0].matches_query("zsh"));
        assert!(entries[0].matches_query("tester"));
    }
}
