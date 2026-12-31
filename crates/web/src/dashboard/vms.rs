// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt;

use beamshift_contracts::{
    ConversationKindWire, SubsystemStateWire, VmHealthStatusWire, VmObservabilityRecord,
};
use leptos::html;
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use super::format::{
    format_bytes, format_optional_bytes, format_uptime, ratio_percent, width_style,
};
use super::thresholds::{STORE_WARN_PERCENT, subsystem_label};
use super::vm_drawer::VmDetailDrawer;
use crate::access::{AccessCtx, ResolvedAccess};
use crate::api::ClientApiError;
use crate::icons::{
    IconAlertCircle, IconCheck, IconChevronRight, IconCircleX, IconClose, IconGitBranch,
    IconServer, IconSquareDashed, IconStop,
};
use crate::session_actions::{SessionActionDeps, stop_vm_and_cleanup};
use crate::styles::{BTN, BTN_DANGER};
use crate::tiles::{ScratchTile, TileSize, project_tile};

pub(super) const VMS_CARD_SHELL_CLS: &str = "rounded-[14px] bg-surface shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] overflow-hidden";
pub(super) const VMS_FILTER_WELL_CLS: &str = "inline-flex items-center gap-0.5 p-[3px] rounded-[10px] bg-well shadow-[inset_0_0_0_1px_var(--border)] flex-wrap";
pub(super) const VMS_TABLE_HEADER_CLS: &str = "hidden @[60rem]:grid @[60rem]:grid-cols-[minmax(190px,1.4fr)_minmax(175px,1.2fr)_minmax(160px,1.1fr)_minmax(150px,1fr)_172px] gap-3 px-4 py-2.5 bg-well text-[12px] font-semibold text-text-muted border-b border-divider";
pub(super) const VMS_TABLE_ROW_CLS: &str = "grid grid-cols-1 @[60rem]:grid-cols-[minmax(190px,1.4fr)_minmax(175px,1.2fr)_minmax(160px,1.1fr)_minmax(150px,1fr)_172px] gap-x-3 gap-y-2.5 items-center px-4 py-3 max-md:px-3";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum VmFilter {
    #[default]
    All,
    NeedsAttention,
    Healthy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VmFilterCounts {
    total: usize,
    needs_attention: usize,
    healthy: usize,
    total_rss_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum VmStopError {
    StopRequest(ClientApiError),
}

impl fmt::Display for VmStopError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StopRequest(err) => err.fmt(formatter),
        }
    }
}

impl Error for VmStopError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::StopRequest(err) => Some(err),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum VmJumpAction {
    OpenProjectTab {
        project_id: String,
        tab_id: String,
    },
    OpenScratchTab {
        tab_id: String,
    },
    OpenManagerChat {
        project_id: String,
        conversation_id: i64,
        subagent_id: Option<i64>,
    },
    OpenCodingChat {
        project_id: String,
        conversation_id: i64,
        subagent_id: Option<i64>,
    },
    OpenScratchChat {
        conversation_id: i64,
    },
    AttachProjectVm {
        project_id: String,
        vm_id: String,
    },
}

impl VmJumpAction {
    #[must_use]
    pub(super) const fn is_chat(&self) -> bool {
        matches!(
            self,
            Self::OpenManagerChat { .. }
                | Self::OpenCodingChat { .. }
                | Self::OpenScratchChat { .. }
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum VmDisplayTile<'a> {
    Scratch,
    Project { id: &'a str, name: &'a str },
    Unassigned,
}

#[must_use]
pub(super) fn vm_display_tile(vm: &VmObservabilityRecord) -> VmDisplayTile<'_> {
    if vm.scratch_name.is_some() {
        VmDisplayTile::Scratch
    } else if let (Some(id), Some(name)) = (vm.project_id.as_deref(), vm.project_name.as_deref()) {
        VmDisplayTile::Project { id, name }
    } else {
        VmDisplayTile::Unassigned
    }
}

#[must_use]
pub(super) fn vm_display_title(vm: &VmObservabilityRecord) -> &str {
    vm.project_name
        .as_deref()
        .or(vm.scratch_name.as_deref())
        .unwrap_or("Unassigned VM")
}

#[must_use]
pub(super) const fn vm_role_badge(vm: &VmObservabilityRecord) -> Option<&'static str> {
    match vm.conversation_kind {
        Some(ConversationKindWire::Manager) => Some("PM"),
        Some(ConversationKindWire::Coding) => Some("coding"),
        Some(ConversationKindWire::Subagent) => Some("subagent"),
        Some(ConversationKindWire::Scratch) => Some("scratch"),
        Some(ConversationKindWire::Unknown) | None => {
            if vm.scratch_name.is_some() {
                Some("scratch")
            } else {
                None
            }
        }
    }
}

pub(super) trait VmStopAccess {
    fn can_stop_project_vm(&self, project_id: &str) -> bool;
    fn can_write_project_manager(&self, project_id: &str) -> bool;
    fn can_stop_scratch_vm(&self) -> bool;
    fn can_stop_unassigned_vm(&self) -> bool;
}

impl VmStopAccess for AccessCtx {
    fn can_stop_project_vm(&self, project_id: &str) -> bool {
        self.can_project_vm_stop(project_id)
    }

    fn can_write_project_manager(&self, project_id: &str) -> bool {
        self.can_project_manager_write(project_id)
    }

    fn can_stop_scratch_vm(&self) -> bool {
        self.can_host_scratch_use()
    }

    fn can_stop_unassigned_vm(&self) -> bool {
        self.can_host_vms_stop()
    }
}

impl VmStopAccess for ResolvedAccess {
    fn can_stop_project_vm(&self, project_id: &str) -> bool {
        self.can_project_vm_stop(project_id)
    }

    fn can_write_project_manager(&self, project_id: &str) -> bool {
        self.can_project_manager_write(project_id)
    }

    fn can_stop_scratch_vm(&self) -> bool {
        self.can_host_scratch_use()
    }

    fn can_stop_unassigned_vm(&self) -> bool {
        self.can_host_vms_stop()
    }
}

pub(super) fn can_stop_vm_record_with_access<A: VmStopAccess>(
    access: &A,
    vm: &VmObservabilityRecord,
) -> bool {
    if let Some(kind) = vm.conversation_kind {
        return match (kind, vm.project_id.as_deref()) {
            (ConversationKindWire::Manager, Some(pid)) => {
                access.can_write_project_manager(pid) || access.can_stop_project_vm(pid)
            }
            (ConversationKindWire::Coding | ConversationKindWire::Subagent, Some(pid)) => {
                access.can_stop_project_vm(pid)
            }
            (ConversationKindWire::Scratch, None) => access.can_stop_scratch_vm(),
            _ => false,
        };
    }
    if let Some(pid) = vm.project_id.as_deref() {
        access.can_stop_project_vm(pid)
    } else if vm.scratch_name.is_some() {
        access.can_stop_scratch_vm()
    } else {
        access.can_stop_unassigned_vm()
    }
}

pub(super) fn can_stop_vm_record(access: Option<AccessCtx>, vm: &VmObservabilityRecord) -> bool {
    access.is_some_and(|ctx| can_stop_vm_record_with_access(&ctx, vm))
}

pub(super) fn resolve_jump_action(
    record: &VmObservabilityRecord,
) -> Option<(&'static str, VmJumpAction)> {
    if let Some(tab_id) = &record.tab_id {
        if let Some(project_id) = &record.project_id {
            return Some((
                "Open",
                VmJumpAction::OpenProjectTab {
                    project_id: project_id.clone(),
                    tab_id: tab_id.clone(),
                },
            ));
        }
        if record.scratch_name.is_some() {
            return Some((
                "Open",
                VmJumpAction::OpenScratchTab {
                    tab_id: tab_id.clone(),
                },
            ));
        }
    }
    if let Some(kind) = record.conversation_kind {
        return match kind {
            ConversationKindWire::Manager => Some((
                "Open",
                VmJumpAction::OpenManagerChat {
                    project_id: record.project_id.clone()?,
                    conversation_id: record.conversation_id?,
                    subagent_id: None,
                },
            )),
            ConversationKindWire::Coding => Some((
                "Open",
                VmJumpAction::OpenCodingChat {
                    project_id: record.project_id.clone()?,
                    conversation_id: record.conversation_id?,
                    subagent_id: None,
                },
            )),
            ConversationKindWire::Scratch => Some((
                "Open",
                VmJumpAction::OpenScratchChat {
                    conversation_id: record.conversation_id?,
                },
            )),
            ConversationKindWire::Subagent => {
                let project_id = record.project_id.clone()?;
                let parent_conversation_id = record.parent_conversation_id?;
                match record.parent_conversation_kind? {
                    ConversationKindWire::Manager => Some((
                        "Open",
                        VmJumpAction::OpenManagerChat {
                            project_id,
                            conversation_id: parent_conversation_id,
                            subagent_id: record.subagent_id,
                        },
                    )),
                    ConversationKindWire::Coding => Some((
                        "Open",
                        VmJumpAction::OpenCodingChat {
                            project_id,
                            conversation_id: parent_conversation_id,
                            subagent_id: record.subagent_id,
                        },
                    )),
                    ConversationKindWire::Subagent
                    | ConversationKindWire::Scratch
                    | ConversationKindWire::Unknown => None,
                }
            }
            ConversationKindWire::Unknown => None,
        };
    }
    if let Some(conversation_id) = record.conversation_id {
        if record.scratch_name.is_some() {
            return Some(("Open", VmJumpAction::OpenScratchChat { conversation_id }));
        }
        return None;
    }
    if record.is_headless
        || beamshift_contracts::is_headless_vm_entrypoint(record.entrypoint.as_deref())
    {
        return None;
    }
    record.project_id.as_ref().map(|project_id| {
        (
            "Attach",
            VmJumpAction::AttachProjectVm {
                project_id: project_id.clone(),
                vm_id: record.id.clone(),
            },
        )
    })
}

#[component]
pub(super) fn RunningVmsSection(
    section_ref: NodeRef<html::Section>,
    vms: RwSignal<Vec<VmObservabilityRecord>>,
    ksm_saved_bytes: Memo<u64>,
    filter: RwSignal<VmFilter>,
    expanded_ids: RwSignal<HashSet<String>>,
    armed_stop: RwSignal<Option<String>>,
    session_deps: SessionActionDeps,
    on_jump: Callback<VmJumpAction>,
    on_vm_stopped: Callback<()>,
    show_toast: Callback<(String, bool)>,
) -> impl IntoView {
    let stopping_ids = RwSignal::new(HashSet::<String>::new());
    let stop_errors = RwSignal::new(HashMap::<String, VmStopError>::new());

    let counts = Memo::new(move |_| {
        vms.with(|list| {
            let total = list.len();
            let needs_attention = list
                .iter()
                .filter(|vm| vm.health != VmHealthStatusWire::Healthy)
                .count();
            let healthy = total.saturating_sub(needs_attention);
            let total_rss_bytes = list
                .iter()
                .filter_map(|vm| vm.host_rss_bytes)
                .fold(0_u64, u64::saturating_add);
            VmFilterCounts {
                total,
                needs_attention,
                healthy,
                total_rss_bytes,
            }
        })
    });

    let visible_ids = Memo::new(move |_| {
        let active_filter = filter.get();
        vms.with(|list| {
            list.iter()
                .filter(|vm| match active_filter {
                    VmFilter::All => true,
                    VmFilter::NeedsAttention => vm.health != VmHealthStatusWire::Healthy,
                    VmFilter::Healthy => vm.health == VmHealthStatusWire::Healthy,
                })
                .map(|vm| vm.id.clone())
                .collect::<Vec<String>>()
        })
    });

    let stop_vm = build_stop_vm_callback(
        armed_stop,
        stopping_ids,
        stop_errors,
        session_deps,
        on_vm_stopped,
    );

    view! {
        <section node_ref=section_ref aria-label="Running VMs" class="flex flex-col gap-2.5 min-w-0">
            <VmsSectionHeader filter=filter counts=counts ksm_saved_bytes=ksm_saved_bytes />

            <div class=VMS_CARD_SHELL_CLS>
                <Show
                    when=move || !visible_ids.with(Vec::is_empty)
                    fallback=move || view! {
                        <EmptyVmState total_count=Signal::derive(move || counts.get().total) filter=filter />
                    }
                >
                    <div
                        class=VMS_TABLE_HEADER_CLS
                        aria-hidden="true"
                    >
                        <span>"VM and workspace"</span>
                        <span>"Health and subsystems"</span>
                        <span>"Host RSS and CPU"</span>
                        <span>"Top process and store"</span>
                        <span class="text-right">"Actions"</span>
                    </div>

                    <div class="divide-y divide-divider">
                        <For
                            each=move || visible_ids.get()
                            key=|id| id.clone()
                            let:vm_id
                        >
                            <VmRow
                                vm_id=vm_id
                                vms=vms
                                expanded_ids=expanded_ids
                                armed_stop=armed_stop
                                stopping_ids=stopping_ids
                                stop_errors=stop_errors
                                on_jump=on_jump
                                on_stop=stop_vm
                                show_toast=show_toast
                            />
                        </For>
                    </div>
                </Show>
            </div>
        </section>
    }
}

#[component]
fn VmsSectionHeader(
    filter: RwSignal<VmFilter>,
    counts: Memo<VmFilterCounts>,
    ksm_saved_bytes: Memo<u64>,
) -> impl IntoView {
    view! {
        <div class="flex items-center justify-between gap-3 flex-wrap">
            <div class="flex items-center gap-2.5 flex-wrap">
                <h2 class="font-display text-[16.5px] font-semibold tracking-[-0.015em] text-text-strong">
                    "Running VMs"
                </h2>
                <div
                    class=VMS_FILTER_WELL_CLS
                    role="group"
                    aria-label="Filter VMs"
                >
                    <FilterButton
                        filter=filter
                        target=VmFilter::All
                        label=Signal::derive(move || format!("All {}", counts.get().total))
                    />
                    <FilterButton
                        filter=filter
                        target=VmFilter::NeedsAttention
                        label=Signal::derive(move || format!("Needs attention {}", counts.get().needs_attention))
                    />
                    <FilterButton
                        filter=filter
                        target=VmFilter::Healthy
                        label=Signal::derive(move || format!("Healthy {}", counts.get().healthy))
                    />
                </div>
            </div>

            <div class="flex items-center gap-2.5 flex-wrap text-[12px] font-mono tabular-nums text-text-muted">
                <span>{move || format!("{} host RSS", format_bytes(counts.get().total_rss_bytes))}</span>
                <Show when=move || ksm_saved_bytes.get() != 0>
                    <span class="text-live">
                        {move || format!("{} KSM saved", format_bytes(ksm_saved_bytes.get()))}
                    </span>
                </Show>
            </div>
        </div>
    }
}

fn build_stop_vm_callback(
    armed_stop: RwSignal<Option<String>>,
    stopping_ids: RwSignal<HashSet<String>>,
    stop_errors: RwSignal<HashMap<String, VmStopError>>,
    session_deps: SessionActionDeps,
    on_vm_stopped: Callback<()>,
) -> Callback<(String, Option<String>)> {
    Callback::new(move |(vm_id, project_id): (String, Option<String>)| {
        if stopping_ids.with_untracked(|set| set.contains(&vm_id)) {
            return;
        }
        armed_stop.set(None);
        stop_errors.update(|map| {
            map.retain(|key, _| key != &vm_id);
        });
        stopping_ids.update(|set| {
            set.extend(std::iter::once(vm_id.clone()));
        });
        spawn_local(async move {
            let result = stop_vm_and_cleanup(session_deps, &vm_id, project_id.as_deref()).await;
            if !stopping_ids.is_disposed() {
                stopping_ids.update(|set| {
                    set.retain(|id| id != &vm_id);
                });
            }
            match result {
                Ok(_) => {
                    if !stopping_ids.is_disposed() {
                        on_vm_stopped.run(());
                    }
                }
                Err(err) => {
                    if stop_errors.is_disposed() {
                        session_deps.show_toast.run((err.to_string(), true));
                    } else {
                        stop_errors.update(|map| {
                            map.retain(|key, _| key != &vm_id);
                            map.extend(std::iter::once((vm_id, VmStopError::StopRequest(err))));
                        });
                    }
                }
            }
        });
    })
}

#[component]
fn FilterButton(
    filter: RwSignal<VmFilter>,
    target: VmFilter,
    label: Signal<String>,
) -> impl IntoView {
    let active = Memo::new(move |_| filter.get() == target);
    let cls = move || {
        if active.get() {
            "h-7 px-2.5 rounded-[7px] text-[12px] font-semibold font-mono tabular-nums whitespace-nowrap bg-surface-hi text-text-strong shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] cursor-pointer transition-colors"
        } else {
            "h-7 px-2.5 rounded-[7px] text-[12px] font-medium font-mono tabular-nums whitespace-nowrap text-text-muted hover:text-text-strong cursor-pointer transition-colors"
        }
    };

    view! {
        <button
            type="button"
            class=cls
            aria-pressed=move || if active.get() { "true" } else { "false" }
            on:click=move |_| filter.set(target)
        >
            {move || label.get()}
        </button>
    }
}

#[component]
fn EmptyVmState(total_count: Signal<usize>, filter: RwSignal<VmFilter>) -> impl IntoView {
    view! {
        <div class="px-5 py-9 flex flex-col items-center text-center gap-2">
            <span class="w-9 h-9 rounded-[10px] bg-surface-hi shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] grid place-items-center text-text-muted">
                <IconServer />
            </span>
            <p class="font-display text-[14px] font-semibold text-text-strong">
                {move || {
                    if total_count.get() == 0 {
                        "No running VMs"
                    } else {
                        match filter.get() {
                            VmFilter::NeedsAttention => "All running VMs are healthy",
                            VmFilter::Healthy => "No healthy VMs right now",
                            VmFilter::All => "No running VMs",
                        }
                    }
                }}
            </p>
            <p class="text-[12.5px] text-text-muted max-w-[38ch]">
                {move || {
                    if total_count.get() == 0 {
                        "Launch an isolated microVM session from a project or scratch workspace to inspect host and guest telemetry here."
                    } else {
                        "Switch the filter above to inspect other running VMs."
                    }
                }}
            </p>
        </div>
    }
}

#[component]
fn VmRow(
    vm_id: String,
    vms: RwSignal<Vec<VmObservabilityRecord>>,
    expanded_ids: RwSignal<HashSet<String>>,
    armed_stop: RwSignal<Option<String>>,
    stopping_ids: RwSignal<HashSet<String>>,
    stop_errors: RwSignal<HashMap<String, VmStopError>>,
    on_jump: Callback<VmJumpAction>,
    on_stop: Callback<(String, Option<String>)>,
    show_toast: Callback<(String, bool)>,
) -> impl IntoView {
    let lookup_id = vm_id.clone();
    let record =
        Memo::new(move |_| vms.with(|list| list.iter().find(|item| item.id == lookup_id).cloned()));

    let expand_check_id = vm_id.clone();
    let is_expanded = Memo::new(move |_| expanded_ids.with(|set| set.contains(&expand_check_id)));

    let err_id = vm_id.clone();
    let row_error = Memo::new(move |_| stop_errors.with(|map| map.get(&err_id).cloned()));

    let toggle_id = vm_id.clone();
    let toggle_expand = move || {
        armed_stop.set(None);
        expanded_ids.update(|set| {
            if set.contains(&toggle_id) {
                set.retain(|id| id != &toggle_id);
            } else {
                set.extend(std::iter::once(toggle_id.clone()));
            }
        });
    };

    let row_wrapper_cls = move || {
        let health = record.with(|rec| rec.as_ref().map(|item| item.health));
        match health {
            Some(VmHealthStatusWire::Unresponsive) => {
                "bg-danger-bg shadow-[inset_3px_0_0_0_var(--danger)] transition-colors"
            }
            Some(VmHealthStatusWire::MemoryPressure | VmHealthStatusWire::StorageWarning) => {
                "bg-warn-bg shadow-[inset_3px_0_0_0_var(--warn)] transition-colors"
            }
            _ => "bg-surface transition-colors",
        }
    };

    let dismiss_err_id = StoredValue::new(vm_id.clone());
    let drawer_id = format!("vm-drawer-{vm_id}");
    let controls_id = StoredValue::new(drawer_id.clone());
    let drawer_id_for_child = StoredValue::new(drawer_id);
    let vm_id_for_drawer = StoredValue::new(vm_id.clone());

    view! {
        <div class=row_wrapper_cls>
            <div class=format!("{VMS_TABLE_ROW_CLS} hover:bg-hover")>
                <button
                    type="button"
                    aria-expanded=move || if is_expanded.get() { "true" } else { "false" }
                    aria-controls=move || is_expanded.get().then(|| controls_id.get_value())
                    class="grid grid-cols-1 @[60rem]:grid-cols-subgrid @[60rem]:col-span-4 gap-2.5 @[60rem]:gap-3 items-center text-left min-w-0 w-full cursor-pointer rounded-lg focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
                    on:click=move |_| toggle_expand()
                >
                    <VmIdentColumn record=record is_expanded=is_expanded />
                    <VmHealthColumn record=record />
                    <VmMemoryColumn record=record />
                    <VmStoreColumn record=record />
                </button>
                <VmActionsColumn
                    vm_id=vm_id
                    record=record
                    armed_stop=armed_stop
                    stopping_ids=stopping_ids
                    on_jump=on_jump
                    on_stop=on_stop
                />
            </div>

            <Show when=move || row_error.get().is_some()>
                {move || {
                    let err = row_error.get()?;
                    Some(view! {
                        <div
                            class="mx-4 mb-3 max-md:mx-3 px-3 py-2 rounded-lg bg-danger-bg shadow-[inset_0_0_0_1px_var(--danger-ring)] flex items-center justify-between gap-2 text-[12px] text-danger-text"
                            role="alert"
                        >
                            <span class="min-w-0 break-words">{err.to_string()}</span>
                            <button
                                type="button"
                                class="w-6 h-6 rounded-md grid place-items-center text-danger-text hover:bg-hover flex-none cursor-pointer"
                                aria-label="Dismiss error"
                                on:click=move |_| {
                                    let clear_id = dismiss_err_id.get_value();
                                    stop_errors.update(|map| {
                                        map.retain(|key, _| key != &clear_id);
                                    });
                                }
                            >
                                <IconClose class="!w-3.5 !h-3.5" />
                            </button>
                        </div>
                    })
                }}
            </Show>

            <Show when=move || is_expanded.get()>
                <VmDetailDrawer
                    drawer_id=drawer_id_for_child.get_value()
                    vm_id=vm_id_for_drawer.get_value()
                    vm=record
                    armed_stop=armed_stop
                    stopping_ids=stopping_ids
                    on_jump=on_jump
                    on_stop=on_stop
                    show_toast=show_toast
                />
            </Show>
        </div>
    }
}

#[component]
fn VmIdentColumn(
    record: Memo<Option<VmObservabilityRecord>>,
    is_expanded: Memo<bool>,
) -> impl IntoView {
    view! {
        <div class="flex items-start gap-2.5 min-w-0">
            <span
                class=move || {
                    if is_expanded.get() {
                        "w-[22px] h-[22px] mt-0.5 rounded-md grid place-items-center text-text-strong flex-none rotate-90 transition-transform"
                    } else {
                        "w-[22px] h-[22px] mt-0.5 rounded-md grid place-items-center text-text-muted flex-none transition-transform"
                    }
                }
                aria-hidden="true"
            >
                <IconChevronRight class="!w-3.5 !h-3.5" />
            </span>

            {move || {
                let Some(vm) = record.get() else {
                    return ().into_any();
                };
                let tile = match vm_display_tile(&vm) {
                    VmDisplayTile::Scratch => {
                        view! { <ScratchTile size=TileSize::Regular /> }.into_any()
                    }
                    VmDisplayTile::Project { id, name } => {
                        view! { {project_tile(id, name, TileSize::Regular)} }.into_any()
                    }
                    VmDisplayTile::Unassigned => view! {
                        <span
                            class="w-[26px] h-[26px] flex-none rounded-[7px] grid place-items-center bg-hover text-text-muted shadow-[inset_0_0_0_1px_var(--border)]"
                            aria-hidden="true"
                        >
                            <IconServer class="!w-3.5 !h-3.5" />
                        </span>
                    }
                    .into_any(),
                };

                let title = vm_display_title(&vm).to_owned();
                let role_badge = vm_role_badge(&vm);

                view! {
                    <>
                        {tile}
                        <div class="min-w-0 flex-1 flex flex-col gap-1">
                            <div class="flex items-center gap-1.5 flex-wrap min-w-0">
                                <span class="text-[13.5px] font-semibold text-text-strong truncate max-w-full">
                                    {title}
                                </span>
                                {role_badge.map(|role| view! {
                                    <span class="h-[19px] px-1.5 rounded-[5px] bg-active shadow-[inset_0_0_0_1px_var(--border)] font-mono text-[11px] font-medium text-text inline-flex items-center">
                                        {role}
                                    </span>
                                })}
                                {vm.branch.map(|branch| view! {
                                    <span class="h-[19px] px-1.5 rounded-[5px] bg-active shadow-[inset_0_0_0_1px_var(--border)] font-mono text-[11px] font-medium text-text inline-flex items-center gap-1 max-w-full truncate">
                                        <IconGitBranch class="!w-3 !h-3 flex-none" />
                                        <span class="truncate">{branch}</span>
                                    </span>
                                })}
                                {vm.entrypoint.map(|ep| view! {
                                    <span class="h-[19px] px-1.5 rounded-[5px] bg-active shadow-[inset_0_0_0_1px_var(--border)] font-mono text-[11px] font-medium text-text inline-flex items-center">
                                        {ep}
                                    </span>
                                })}
                            </div>
                            <div class="flex items-center gap-2 flex-wrap font-mono tabular-nums text-[11.5px] text-text-muted">
                                <span>{vm.id}</span>
                                {vm.launcher_version.map(|ver| view! { <span class="truncate max-w-full">{ver}</span> })}
                                {vm.uptime_seconds.map(|up| view! { <span>{format!("up {}", format_uptime(up))}</span> })}
                            </div>
                        </div>
                    </>
                }
                .into_any()
            }}
        </div>
    }
}

#[component]
fn VmHealthColumn(record: Memo<Option<VmObservabilityRecord>>) -> impl IntoView {
    view! {
        <div class="flex flex-col gap-1.5 min-w-0">
            {move || {
                let Some(vm) = record.get() else {
                    return ().into_any();
                };
                let (badge_cls, dot_cls, label) = match vm.health {
                    VmHealthStatusWire::Healthy => (
                        "bg-live-bg text-live shadow-[inset_0_0_0_1px_var(--live-ring)]",
                        "w-[7px] h-[7px] rounded-full bg-live flex-none",
                        "Healthy",
                    ),
                    VmHealthStatusWire::MemoryPressure => (
                        "bg-warn-bg text-warn shadow-[inset_0_0_0_1px_var(--warn-ring)]",
                        "w-[7px] h-[7px] rounded-full bg-warn flex-none",
                        "Memory pressure",
                    ),
                    VmHealthStatusWire::StorageWarning => (
                        "bg-warn-bg text-warn shadow-[inset_0_0_0_1px_var(--warn-ring)]",
                        "w-[7px] h-[7px] rounded-full bg-warn flex-none",
                        "Storage warning",
                    ),
                    VmHealthStatusWire::Unresponsive => (
                        "bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)]",
                        "w-[7px] h-[7px] rounded-full bg-danger motion-safe:animate-live-pulse flex-none",
                        "Unresponsive",
                    ),
                    VmHealthStatusWire::Unknown => (
                        "bg-active text-text-muted shadow-[inset_0_0_0_1px_var(--border)]",
                        "w-[7px] h-[7px] rounded-full bg-text-faint flex-none",
                        "Unknown",
                    ),
                };

                let detail_view = if vm.health == VmHealthStatusWire::Unresponsive {
                    view! {
                        <span class="text-[12px] text-danger-text font-medium leading-[1.35] break-words">
                            {vm.health_summary}
                        </span>
                    }
                    .into_any()
                } else {
                    let checks = vm
                        .subsystems
                        .into_iter()
                        .map(|sub| {
                            let icon = match sub.state {
                                SubsystemStateWire::Ok => {
                                    view! { <IconCheck class="!w-3 !h-3 text-live flex-none" /> }.into_any()
                                }
                                SubsystemStateWire::Warn => {
                                    view! { <IconAlertCircle class="!w-3 !h-3 text-warn flex-none" /> }.into_any()
                                }
                                SubsystemStateWire::Failed => {
                                    view! { <IconCircleX class="!w-3 !h-3 text-danger-text flex-none" /> }.into_any()
                                }
                                SubsystemStateWire::Unknown => {
                                    view! { <IconSquareDashed class="!w-3 !h-3 text-text-faint flex-none" /> }.into_any()
                                }
                            };
                            view! {
                                <span class="inline-flex items-center gap-1 whitespace-nowrap">
                                    {icon}
                                    <span>{subsystem_label(sub.kind)}</span>
                                </span>
                            }
                        })
                        .collect_view();
                    view! {
                        <div class="flex items-center gap-x-2 gap-y-1 flex-wrap text-[11px] font-mono text-text-muted">
                            {checks}
                        </div>
                    }
                    .into_any()
                };

                view! {
                    <>
                        <div>
                            <span class=format!("inline-flex items-center gap-1.5 h-5 px-2 rounded-md text-[11px] font-semibold whitespace-nowrap {badge_cls}")>
                                <span class=dot_cls aria-hidden="true"></span>
                                <span>{label}</span>
                            </span>
                        </div>
                        {detail_view}
                    </>
                }
                .into_any()
            }}
        </div>
    }
}

#[component]
fn VmMemoryColumn(record: Memo<Option<VmObservabilityRecord>>) -> impl IntoView {
    view! {
        <div class="flex flex-col gap-1 min-w-0 font-mono tabular-nums">
            {move || {
                let Some(vm) = record.get() else {
                    return ().into_any();
                };
                let cpu_label = vm.host_cpu_percent.map(|cpu| format!("{cpu:.1}% CPU"));
                let mut sub_parts = Vec::new();
                if let Some(pss) = vm.host_pss_bytes {
                    sub_parts.push(format!("PSS {}", format_bytes(pss)));
                }
                if let Some(shared) = vm.host_shared_bytes {
                    sub_parts.push(format!("Shared {}", format_bytes(shared)));
                }
                let pss_line = sub_parts.join(" · ");

                let bar_view = vm.guest_mem_launched_bytes.filter(|&max_mem| max_mem > 0).map(|max_mem| {
                    let anon_pct = ratio_percent(vm.guest_anon_bytes.unwrap_or(0), max_mem);
                    let cache_pct = ratio_percent(vm.guest_cache_bytes.unwrap_or(0), max_mem);
                    let tmpfs_pct = ratio_percent(vm.guest_tmpfs_bytes.unwrap_or(0), max_mem);
                    let anon_cls = if vm.health == VmHealthStatusWire::MemoryPressure {
                        "bg-warn h-full"
                    } else {
                        "bg-info h-full"
                    };
                    view! {
                        <div
                            class="flex w-full h-[5px] rounded-[3px] bg-bar-track overflow-hidden gap-px"
                            role="img"
                            aria-label="VM memory breakdown"
                        >
                            <span class=anon_cls style=width_style(anon_pct)></span>
                            <span class="bg-review h-full" style=width_style(cache_pct)></span>
                            <span class="bg-live h-full" style=width_style(tmpfs_pct)></span>
                        </div>
                    }
                });

                view! {
                    <>
                        <div class="flex items-baseline justify-between gap-2">
                            <span class="font-display text-[14.5px] font-semibold text-text-strong whitespace-nowrap">
                                {format_optional_bytes(vm.host_rss_bytes)}
                            </span>
                            {cpu_label.map(|cpu| view! {
                                <span class="text-[11.5px] text-text-muted whitespace-nowrap">{cpu}</span>
                            })}
                        </div>
                        {bar_view}
                        {(!pss_line.is_empty()).then(|| view! {
                            <span class="text-[11px] text-text-muted truncate">{pss_line}</span>
                        })}
                    </>
                }
                .into_any()
            }}
        </div>
    }
}

#[component]
fn VmStoreColumn(record: Memo<Option<VmObservabilityRecord>>) -> impl IntoView {
    view! {
        <div class="flex flex-col gap-1 min-w-0 font-mono tabular-nums">
            {move || {
                let Some(vm) = record.get() else {
                    return ().into_any();
                };
                let top_view = if let Some(top) = vm.top_processes.first() {
                    view! {
                        <div class="flex items-baseline justify-between gap-1.5 text-[12px] min-w-0">
                            <span class="font-semibold text-text-strong truncate">{top.name.clone()}</span>
                            <span class="text-[11.5px] text-text-muted whitespace-nowrap flex-none">
                                {format_bytes(top.resident_bytes)}
                            </span>
                        </div>
                    }
                    .into_any()
                } else {
                    view! {
                        <span class="text-[11.5px] text-text-muted font-sans">"Guest processes unavailable"</span>
                    }
                    .into_any()
                };

                let store_view = match (vm.store_used_bytes, vm.store_total_bytes) {
                    (Some(used), Some(total)) if total > 0 => {
                        let pct = ratio_percent(used, total);
                        let bar_cls = if pct >= STORE_WARN_PERCENT {
                            "bg-warn h-full"
                        } else {
                            "bg-info h-full"
                        };
                        view! {
                            <div class="flex flex-col gap-1">
                                <div class="flex items-center justify-between gap-1.5 text-[11px] text-text-muted">
                                    <span class="truncate">"/nix/.rw-store"</span>
                                    <span class="whitespace-nowrap flex-none">
                                        {format!("{} / {}", format_bytes(used), format_bytes(total))}
                                    </span>
                                </div>
                                <div
                                    class="flex w-full h-1 rounded-sm bg-bar-track overflow-hidden"
                                    role="meter"
                                    aria-label="Writable store usage"
                                    aria-valuemin="0"
                                    aria-valuemax="100"
                                    aria-valuenow=format!("{pct:.0}")
                                >
                                    <span class=bar_cls style=width_style(pct)></span>
                                </div>
                            </div>
                        }
                        .into_any()
                    }
                    _ => view! {
                        <span class="text-[11px] text-text-faint">"/nix/.rw-store —"</span>
                    }
                    .into_any(),
                };

                view! {
                    <>
                        {top_view}
                        {store_view}
                    </>
                }
                .into_any()
            }}
        </div>
    }
}

#[component]
fn VmActionsColumn(
    vm_id: String,
    record: Memo<Option<VmObservabilityRecord>>,
    armed_stop: RwSignal<Option<String>>,
    stopping_ids: RwSignal<HashSet<String>>,
    on_jump: Callback<VmJumpAction>,
    on_stop: Callback<(String, Option<String>)>,
) -> impl IntoView {
    let access = use_context::<AccessCtx>();
    let armed_id = vm_id.clone();
    let is_armed =
        Memo::new(move |_| armed_stop.with(|armed| armed.as_deref() == Some(armed_id.as_str())));

    let stop_check_id = vm_id.clone();
    let is_stopping = Memo::new(move |_| stopping_ids.with(|set| set.contains(&stop_check_id)));

    view! {
        <div class="flex items-center justify-start @[60rem]:justify-end gap-1.5 flex-wrap">
            {move || {
                let Some(vm) = record.get() else {
                    return ().into_any();
                };
                let can_stop = can_stop_vm_record(access, &vm);
                let is_unresponsive = vm.health == VmHealthStatusWire::Unresponsive;
                let stop_vm_id = vm_id.clone();
                let arm_vm_id = vm_id.clone();
                let project_id = vm.project_id.clone();

                if is_stopping.get() {
                    return view! {
                        <button
                            type="button"
                            disabled=true
                            class=format!("{BTN_DANGER} !min-h-8 max-md:!min-h-11 !px-2.5 !text-[12.5px]")
                        >
                            "Stopping…"
                        </button>
                    }
                    .into_any();
                }

                if can_stop && is_armed.get() {
                    return view! {
                        <>
                            <button
                                type="button"
                                class="inline-flex items-center justify-center gap-1.5 min-h-8 max-md:min-h-11 px-2.5 rounded-[9px] font-semibold text-[12.5px] whitespace-nowrap bg-danger text-on-danger hover:opacity-90 transition-opacity cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
                                on:click=move |_| on_stop.run((stop_vm_id.clone(), project_id.clone()))
                            >
                                "Confirm stop"
                            </button>
                            <button
                                type="button"
                                class=format!("{BTN} !min-h-8 max-md:!min-h-11 !px-2.5 !text-[12.5px]")
                                on:click=move |_| armed_stop.set(None)
                            >
                                "Cancel"
                            </button>
                        </>
                    }
                    .into_any();
                }

                let jump = (!is_unresponsive)
                    .then(|| resolve_jump_action(&vm))
                    .flatten();
                let stop_cls = if is_unresponsive {
                    "inline-flex items-center justify-center gap-1.5 min-h-8 max-md:min-h-11 px-2.5 rounded-[9px] font-semibold text-[12.5px] whitespace-nowrap bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger)] hover:opacity-90 transition-opacity cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
                } else {
                    "inline-flex items-center justify-center gap-1.5 min-h-8 max-md:min-h-11 px-2.5 rounded-[9px] font-medium text-[12.5px] whitespace-nowrap bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] hover:opacity-90 transition-opacity cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
                };

                view! {
                    <>
                        {jump.map(|(label, action)| {
                            view! {
                                <button
                                    type="button"
                                    class=format!("{BTN} !min-h-8 max-md:!min-h-11 !px-2.5 !text-[12.5px]")
                                    on:click=move |_| on_jump.run(action.clone())
                                >
                                    {label}
                                </button>
                            }
                        })}
                        {can_stop.then(|| view! {
                            <button
                                type="button"
                                class=stop_cls
                                on:click=move |event| {
                                    event.stop_propagation();
                                    armed_stop.set(Some(arm_vm_id.clone()));
                                }
                            >
                                {is_unresponsive.then(|| view! { <IconStop class="!w-3 !h-3" /> })}
                                <span>"Stop"</span>
                            </button>
                        })}
                    </>
                }
                .into_any()
            }}
        </div>
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use beamshift_contracts::{
        ConversationKindWire, EffectivePermissionsDto, MeResponse, VmHealthStatusWire,
        VmObservabilityRecord,
    };

    use super::{
        VmDisplayTile, VmJumpAction, can_stop_vm_record_with_access, resolve_jump_action,
        vm_display_tile, vm_display_title, vm_role_badge,
    };
    use crate::access::ResolvedAccess;

    fn sample_vm(project_id: Option<&str>, scratch_name: Option<&str>) -> VmObservabilityRecord {
        VmObservabilityRecord {
            id: String::from("vm-1"),
            project_id: project_id.map(str::to_owned),
            project_name: project_id.map(str::to_owned),
            branch: None,
            scratch_name: scratch_name.map(str::to_owned),
            tab_id: None,
            conversation_id: None,
            conversation_kind: None,
            parent_conversation_id: None,
            parent_conversation_kind: None,
            subagent_id: None,
            is_headless: false,
            entrypoint: None,
            launcher_version: None,
            pid: Some(42),
            uptime_seconds: Some(10),
            host_rss_bytes: Some(1024),
            host_pss_bytes: None,
            host_shared_bytes: None,
            host_cpu_percent: None,
            guest_anon_bytes: None,
            guest_cache_bytes: None,
            guest_tmpfs_bytes: None,
            guest_balloon_held_bytes: None,
            guest_mem_launched_bytes: None,
            store_used_bytes: None,
            store_total_bytes: None,
            health: VmHealthStatusWire::Healthy,
            health_summary: String::new(),
            subsystems: Vec::new(),
            top_processes: Vec::new(),
            diagnostic_lines: Vec::new(),
        }
    }

    fn resolved_with(global: Vec<i64>, projects: BTreeMap<String, Vec<i64>>) -> ResolvedAccess {
        ResolvedAccess::from_me(MeResponse {
            link_id: 1,
            label: None,
            role_id: 1,
            role_name: String::from("Role"),
            effective: EffectivePermissionsDto {
                global_permission_ids: global,
                project_permission_ids: projects,
            },
            schema: crate::access::tests::builtin_schema(),
        })
    }

    #[test]
    fn can_stop_vm_record_routes_by_project_scratch_and_unassigned() {
        let project_vm = sample_vm(Some("alpha"), None);
        let other_project_vm = sample_vm(Some("beta"), None);
        let scratch_vm = sample_vm(None, Some("scratch-1"));
        let unassigned_vm = sample_vm(None, None);

        let project_only = resolved_with(
            Vec::new(),
            BTreeMap::from([(String::from("alpha"), vec![13])]),
        );
        assert!(can_stop_vm_record_with_access(&project_only, &project_vm));
        assert!(!can_stop_vm_record_with_access(
            &project_only,
            &other_project_vm
        ));
        assert!(!can_stop_vm_record_with_access(&project_only, &scratch_vm));
        assert!(!can_stop_vm_record_with_access(
            &project_only,
            &unassigned_vm
        ));

        let scratch_only = resolved_with(vec![24], BTreeMap::new());
        assert!(!can_stop_vm_record_with_access(&scratch_only, &project_vm));
        assert!(can_stop_vm_record_with_access(&scratch_only, &scratch_vm));
        assert!(!can_stop_vm_record_with_access(
            &scratch_only,
            &unassigned_vm
        ));

        let host_vms_only = resolved_with(vec![31], BTreeMap::new());
        assert!(!can_stop_vm_record_with_access(&host_vms_only, &project_vm));
        assert!(!can_stop_vm_record_with_access(&host_vms_only, &scratch_vm));
        assert!(can_stop_vm_record_with_access(
            &host_vms_only,
            &unassigned_vm
        ));
    }

    #[test]
    fn can_stop_vm_record_matches_backend_oracle_for_managed_conversations() {
        let mut pm_vm = sample_vm(Some("alpha"), None);
        pm_vm.conversation_id = Some(10);
        pm_vm.conversation_kind = Some(ConversationKindWire::Manager);

        let mut coding_vm = sample_vm(Some("alpha"), None);
        coding_vm.conversation_id = Some(11);
        coding_vm.conversation_kind = Some(ConversationKindWire::Coding);

        let mut subagent_vm = sample_vm(Some("alpha"), None);
        subagent_vm.conversation_id = Some(12);
        subagent_vm.conversation_kind = Some(ConversationKindWire::Subagent);

        let mut scratch_conv_vm = sample_vm(None, Some("scratch-2026"));
        scratch_conv_vm.conversation_id = Some(13);
        scratch_conv_vm.conversation_kind = Some(ConversationKindWire::Scratch);

        let manager_write = resolved_with(
            Vec::new(),
            BTreeMap::from([(String::from("alpha"), vec![16])]),
        );
        assert!(can_stop_vm_record_with_access(&manager_write, &pm_vm));
        assert!(!can_stop_vm_record_with_access(&manager_write, &coding_vm));
        assert!(!can_stop_vm_record_with_access(
            &manager_write,
            &subagent_vm
        ));

        let project_vm_stop = resolved_with(
            Vec::new(),
            BTreeMap::from([(String::from("alpha"), vec![13])]),
        );
        assert!(can_stop_vm_record_with_access(&project_vm_stop, &pm_vm));
        assert!(can_stop_vm_record_with_access(&project_vm_stop, &coding_vm));
        assert!(can_stop_vm_record_with_access(
            &project_vm_stop,
            &subagent_vm
        ));

        let manager_read_only = resolved_with(
            Vec::new(),
            BTreeMap::from([(String::from("alpha"), vec![15])]),
        );
        assert!(!can_stop_vm_record_with_access(&manager_read_only, &pm_vm));

        let host_vms_only = resolved_with(vec![31], BTreeMap::new());
        assert!(!can_stop_vm_record_with_access(&host_vms_only, &pm_vm));
        assert!(!can_stop_vm_record_with_access(
            &host_vms_only,
            &scratch_conv_vm
        ));

        let scratch_only = resolved_with(vec![24], BTreeMap::new());
        assert!(can_stop_vm_record_with_access(
            &scratch_only,
            &scratch_conv_vm
        ));
    }

    #[test]
    fn vm_display_identity_shows_project_tile_title_and_role_badges() {
        let mut pm_vm = sample_vm(Some("alpha"), None);
        pm_vm.project_name = Some(String::from("Alpha App"));
        pm_vm.conversation_id = Some(42);
        pm_vm.conversation_kind = Some(ConversationKindWire::Manager);
        assert_eq!(
            vm_display_tile(&pm_vm),
            VmDisplayTile::Project {
                id: "alpha",
                name: "Alpha App",
            }
        );
        assert_eq!(vm_display_title(&pm_vm), "Alpha App");
        assert_eq!(vm_role_badge(&pm_vm), Some("PM"));

        let mut coding_vm = sample_vm(Some("alpha"), None);
        coding_vm.conversation_kind = Some(ConversationKindWire::Coding);
        assert_eq!(vm_role_badge(&coding_vm), Some("coding"));

        let mut subagent_vm = sample_vm(Some("alpha"), None);
        subagent_vm.conversation_kind = Some(ConversationKindWire::Subagent);
        assert_eq!(vm_role_badge(&subagent_vm), Some("subagent"));

        let mut scratch_vm = sample_vm(None, Some("swift-fox"));
        scratch_vm.conversation_kind = Some(ConversationKindWire::Scratch);
        assert_eq!(vm_display_tile(&scratch_vm), VmDisplayTile::Scratch);
        assert_eq!(vm_display_title(&scratch_vm), "swift-fox");
        assert_eq!(vm_role_badge(&scratch_vm), Some("scratch"));

        let unassigned = sample_vm(None, None);
        assert_eq!(vm_display_tile(&unassigned), VmDisplayTile::Unassigned);
        assert_eq!(vm_display_title(&unassigned), "Unassigned VM");
        assert_eq!(vm_role_badge(&unassigned), None);
    }

    #[test]
    fn resolve_jump_action_opens_managed_conversations_and_never_attaches() {
        let mut pm_vm = sample_vm(Some("alpha"), None);
        pm_vm.conversation_id = Some(42);
        pm_vm.conversation_kind = Some(ConversationKindWire::Manager);
        assert_eq!(
            resolve_jump_action(&pm_vm),
            Some((
                "Open",
                VmJumpAction::OpenManagerChat {
                    project_id: String::from("alpha"),
                    conversation_id: 42,
                    subagent_id: None,
                }
            ))
        );

        let mut coding_vm = sample_vm(Some("alpha"), None);
        coding_vm.conversation_id = Some(55);
        coding_vm.conversation_kind = Some(ConversationKindWire::Coding);
        assert_eq!(
            resolve_jump_action(&coding_vm),
            Some((
                "Open",
                VmJumpAction::OpenCodingChat {
                    project_id: String::from("alpha"),
                    conversation_id: 55,
                    subagent_id: None,
                }
            ))
        );

        let mut sub_pm_vm = sample_vm(Some("alpha"), None);
        sub_pm_vm.conversation_id = Some(88);
        sub_pm_vm.conversation_kind = Some(ConversationKindWire::Subagent);
        sub_pm_vm.parent_conversation_id = Some(42);
        sub_pm_vm.parent_conversation_kind = Some(ConversationKindWire::Manager);
        sub_pm_vm.subagent_id = Some(7);
        assert_eq!(
            resolve_jump_action(&sub_pm_vm),
            Some((
                "Open",
                VmJumpAction::OpenManagerChat {
                    project_id: String::from("alpha"),
                    conversation_id: 42,
                    subagent_id: Some(7),
                }
            ))
        );

        let mut sub_coding_vm = sample_vm(Some("alpha"), None);
        sub_coding_vm.conversation_id = Some(89);
        sub_coding_vm.conversation_kind = Some(ConversationKindWire::Subagent);
        sub_coding_vm.parent_conversation_id = Some(55);
        sub_coding_vm.parent_conversation_kind = Some(ConversationKindWire::Coding);
        sub_coding_vm.subagent_id = Some(8);
        assert_eq!(
            resolve_jump_action(&sub_coding_vm),
            Some((
                "Open",
                VmJumpAction::OpenCodingChat {
                    project_id: String::from("alpha"),
                    conversation_id: 55,
                    subagent_id: Some(8),
                }
            ))
        );

        let mut managed_without_kind = sample_vm(Some("alpha"), None);
        managed_without_kind.conversation_id = Some(99);
        assert_eq!(resolve_jump_action(&managed_without_kind), None);

        let mut scratch_vm = sample_vm(None, Some("scratch-2026"));
        scratch_vm.conversation_id = Some(77);
        assert_eq!(
            resolve_jump_action(&scratch_vm),
            Some((
                "Open",
                VmJumpAction::OpenScratchChat {
                    conversation_id: 77
                }
            ))
        );

        let unmanaged_project_vm = sample_vm(Some("alpha"), None);
        assert_eq!(
            resolve_jump_action(&unmanaged_project_vm),
            Some((
                "Attach",
                VmJumpAction::AttachProjectVm {
                    project_id: String::from("alpha"),
                    vm_id: String::from("vm-1"),
                }
            ))
        );

        let mut headless_entrypoint_vm = sample_vm(Some("alpha"), None);
        headless_entrypoint_vm.entrypoint = Some(String::from("beamshift-agentd"));
        assert_eq!(resolve_jump_action(&headless_entrypoint_vm), None);

        let mut headless_structural_vm = sample_vm(Some("alpha"), None);
        headless_structural_vm.is_headless = true;
        assert_eq!(resolve_jump_action(&headless_structural_vm), None);
    }
}
