// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::cmp::Ordering;
use std::rc::Rc;

use beamshift_contracts::{
    ProjectRecord, RunningVmSummary, ScratchSummary, TabKindWire, TabOwnerWire, TabStateWire,
    TabSummary,
};
use leptos::prelude::*;
use wasm_bindgen::JsValue;

use crate::float_convert::float_to_u32;
use crate::timer::BrowserTimer;

const SECS_PER_MINUTE: u64 = 60;
const MINUTES_PER_HOUR: u64 = 60;
const MILLIS_PER_SEC: u32 = 1_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Workspace {
    Empty,
    Project(ProjectRecord),
    Scratch,
}

impl Workspace {
    pub fn owns_tab(&self, tab: &TabSummary) -> bool {
        match self {
            Self::Empty => false,
            Self::Project(project) => tab.owner.project_id() == Some(project.id.as_str()),
            Self::Scratch => tab.owner.scratch().is_some(),
        }
    }

    pub fn owns_vm(&self, vm: &RunningVmSummary) -> bool {
        match self {
            Self::Empty => false,
            Self::Project(project) => {
                vm.scratch.is_none()
                    && vm
                        .project_path
                        .as_deref()
                        .is_none_or(|path| path == project.root_path)
            }
            Self::Scratch => vm.scratch.is_some(),
        }
    }

    pub fn session_owner(&self) -> Option<SessionOwner> {
        match self {
            Self::Empty => None,
            Self::Project(project) => Some(SessionOwner::Project(project.id.clone())),
            Self::Scratch => Some(SessionOwner::Scratch),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionOwner {
    Project(String),
    Scratch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionRequest {
    LaunchVm {
        owner: SessionOwner,
        entrypoint: Option<String>,
        label: String,
    },
    AttachVm {
        owner: SessionOwner,
        vm_id: String,
    },
    HostShell {
        project_id: String,
        label: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionTarget {
    Tab(String),
    DetachedVm(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionPlace {
    Project(ProjectRecord),
    Scratch(ScratchSummary),
}

impl SessionPlace {
    pub fn owner(&self) -> SessionOwner {
        match self {
            Self::Project(project) => SessionOwner::Project(project.id.clone()),
            Self::Scratch(_) => SessionOwner::Scratch,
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
}

impl SessionRuntime {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Vm => "vm",
            Self::Host => "host",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionEntry {
    pub target: SessionTarget,
    pub place: SessionPlace,
    pub harness: String,
    pub runtime: SessionRuntime,
    pub status: SessionStatus,
    pub uptime_secs: Option<u64>,
}

impl SessionEntry {
    pub fn label(&self) -> String {
        format!("{} · {}", self.harness, self.runtime.label())
    }

    pub fn path(&self) -> &str {
        match &self.place {
            SessionPlace::Project(project) => &project.root_path,
            SessionPlace::Scratch(scratch) => &scratch.path,
        }
    }

    pub fn is_scratch(&self) -> bool {
        matches!(self.place, SessionPlace::Scratch(_))
    }

    pub fn tab_id(&self) -> Option<&str> {
        match &self.target {
            SessionTarget::Tab(id) => Some(id),
            SessionTarget::DetachedVm(_) => None,
        }
    }

    pub fn matches_query(&self, query: &str) -> bool {
        let place_name = match &self.place {
            SessionPlace::Project(project) => project.name.as_str(),
            SessionPlace::Scratch(scratch) => scratch.name.as_str(),
        };
        [place_name, self.label().as_str(), self.path()]
            .iter()
            .any(|text| text.to_lowercase().contains(query))
    }
}

pub fn current_unix_secs() -> u64 {
    u64::from(float_to_u32(
        js_sys::Date::now() / f64::from(MILLIS_PER_SEC),
    ))
}

pub fn is_vm_detached(vm: &RunningVmSummary, tabs: &[TabSummary]) -> bool {
    !tabs
        .iter()
        .any(|tab| tab.vm_id.as_deref() == Some(vm.id.as_str()))
}

pub fn collect_sessions(
    tabs: &[TabSummary],
    vms: &[RunningVmSummary],
    projects: &[ProjectRecord],
    now_secs: u64,
) -> Vec<SessionEntry> {
    let open = tabs
        .iter()
        .filter_map(|tab| tab_entry(tab, vms, projects, now_secs));
    let detached = vms
        .iter()
        .filter(|vm| is_vm_detached(vm, tabs))
        .filter_map(|vm| detached_vm_entry(vm, projects));
    let mut entries: Vec<SessionEntry> = open.chain(detached).collect();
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
    now_secs: u64,
) -> Option<SessionEntry> {
    let place = match &tab.owner {
        TabOwnerWire::Scratch(scratch) => SessionPlace::Scratch(scratch.clone()),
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
    let harness = tab
        .entrypoint
        .clone()
        .or_else(|| vm.and_then(|vm| vm.entrypoint.clone()))
        .unwrap_or_else(|| tab.label.clone());
    let status = match tab.state {
        TabStateWire::Running => SessionStatus::Live,
        TabStateWire::Booting => SessionStatus::Booting,
        TabStateWire::Exited { .. } | TabStateWire::Unknown => SessionStatus::Ended,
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
        uptime_secs: vm.and_then(|vm| vm.uptime_secs).or(tab_age),
    })
}

fn detached_vm_entry(vm: &RunningVmSummary, projects: &[ProjectRecord]) -> Option<SessionEntry> {
    let place = if let Some(scratch) = &vm.scratch {
        SessionPlace::Scratch(scratch.clone())
    } else {
        let path = vm.project_path.as_deref()?;
        SessionPlace::Project(
            projects
                .iter()
                .find(|project| project.root_path == path)?
                .clone(),
        )
    };
    Some(SessionEntry {
        target: SessionTarget::DetachedVm(vm.id.clone()),
        place,
        harness: vm
            .entrypoint
            .clone()
            .unwrap_or_else(|| String::from("shell")),
        runtime: SessionRuntime::Vm,
        status: SessionStatus::Live,
        uptime_secs: vm.uptime_secs,
    })
}

fn compare_most_recent_first(left: &SessionEntry, right: &SessionEntry) -> Ordering {
    match (left.uptime_secs, right.uptime_secs) {
        (Some(left_secs), Some(right_secs)) => left_secs.cmp(&right_secs),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
    .then_with(|| target_key(&left.target).cmp(target_key(&right.target)))
}

fn target_key(target: &SessionTarget) -> &str {
    match target {
        SessionTarget::Tab(id) | SessionTarget::DetachedVm(id) => id,
    }
}
