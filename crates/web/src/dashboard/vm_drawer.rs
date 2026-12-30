// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::time::Duration;

use beamshift_contracts::{SubsystemStateWire, VmHealthStatusWire, VmObservabilityRecord};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use super::format::{
    format_bytes, format_optional_bytes, format_uptime, pluralize, ratio_percent, width_style,
};
use super::thresholds::{STORE_WARN_PERCENT, subsystem_label};
use super::vms::{VmJumpAction, can_stop_vm_record, resolve_jump_action};
use crate::access::AccessCtx;
use crate::clipboard::write_text_to_clipboard;
use crate::icons::{
    IconAlertCircle, IconCheck, IconCircleX, IconCopy, IconMessageSquare, IconSquareDashed,
    IconStop, IconTerminal,
};
use crate::styles::{BTN, BTN_DANGER};

const COPIED_FEEDBACK_DURATION: Duration = Duration::from_secs(2);

#[component]
pub(super) fn VmDetailDrawer(
    drawer_id: String,
    vm_id: String,
    vm: Memo<Option<VmObservabilityRecord>>,
    armed_stop: RwSignal<Option<String>>,
    stopping_ids: RwSignal<HashSet<String>>,
    on_jump: Callback<VmJumpAction>,
    on_stop: Callback<(String, Option<String>)>,
    show_toast: Callback<(String, bool)>,
) -> impl IntoView {
    let is_unresponsive = Memo::new(move |_| {
        vm.with(|rec| {
            rec.as_ref()
                .is_some_and(|item| item.health == VmHealthStatusWire::Unresponsive)
        })
    });
    let has_diagnostics = Memo::new(move |_| {
        vm.with(|rec| {
            rec.as_ref()
                .is_some_and(|item| !item.diagnostic_lines.is_empty())
        })
    });

    view! {
        <div id=drawer_id class="px-3 pb-3 @[60rem]:pl-12 @[60rem]:pr-4 @[60rem]:pb-4">
            <div class=move || {
                let ring = if is_unresponsive.get() {
                    "shadow-[inset_0_0_0_1px_var(--danger-ring)]"
                } else {
                    "shadow-[inset_0_0_0_1px_var(--border)]"
                };
                format!("rounded-xl bg-well p-3.5 max-md:p-3 flex flex-col gap-3 {ring}")
            }>
                <div class="grid grid-cols-1 @[60rem]:grid-cols-3 gap-3">
                    <GuestMemoryCard vm=vm />
                    <GuestProcessesCard vm=vm />
                    <SubsystemsCard vm=vm />
                </div>

                <Show when=move || has_diagnostics.get()>
                    <DiagnosticLinesBox vm=vm />
                </Show>

                <DrawerFooter
                    vm_id=vm_id
                    vm=vm
                    armed_stop=armed_stop
                    stopping_ids=stopping_ids
                    on_jump=on_jump
                    on_stop=on_stop
                    show_toast=show_toast
                />
            </div>
        </div>
    }
}

#[component]
fn GuestMemoryCard(vm: Memo<Option<VmObservabilityRecord>>) -> impl IntoView {
    view! {
        <div class="rounded-[10px] bg-surface shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] p-3 flex flex-col gap-2 min-w-0 font-mono tabular-nums">
            {move || {
                let Some(record) = vm.get() else {
                    return ().into_any();
                };
                let anon = record.guest_anon_bytes.unwrap_or(0);
                let cache = record.guest_cache_bytes.unwrap_or(0);
                let tmpfs = record.guest_tmpfs_bytes.unwrap_or(0);
                let balloon = record.guest_balloon_held_bytes.unwrap_or(0);
                let launched = record.guest_mem_launched_bytes.unwrap_or(0);
                let sum_parts = anon
                    .saturating_add(cache)
                    .saturating_add(tmpfs)
                    .saturating_add(balloon);
                let total_basis = launched.max(sum_parts);
                let anon_pct = ratio_percent(anon, total_basis);
                let cache_pct = ratio_percent(cache, total_basis);
                let tmpfs_pct = ratio_percent(tmpfs, total_basis);
                let balloon_pct = ratio_percent(balloon, total_basis);
                let anon_bar_cls = if record.health == VmHealthStatusWire::MemoryPressure {
                    "bg-warn h-full"
                } else {
                    "bg-info h-full"
                };
                let anon_swatch_cls = if record.health == VmHealthStatusWire::MemoryPressure {
                    "w-1.5 h-1.5 rounded-[2px] bg-warn flex-none"
                } else {
                    "w-1.5 h-1.5 rounded-[2px] bg-info flex-none"
                };
                let has_guest_mem = record.guest_anon_bytes.is_some()
                    || record.guest_cache_bytes.is_some()
                    || record.guest_tmpfs_bytes.is_some()
                    || record.guest_balloon_held_bytes.is_some()
                    || record.guest_mem_launched_bytes.is_some();

                let header_mem = match (record.host_rss_bytes, record.guest_mem_launched_bytes) {
                    (Some(rss), Some(max_mem)) => {
                        format!("{} / {}", format_bytes(rss), format_bytes(max_mem))
                    }
                    (Some(rss), None) => format!("RSS {}", format_bytes(rss)),
                    (None, Some(max_mem)) => format!("— / {}", format_bytes(max_mem)),
                    (None, None) => String::from("RSS —"),
                };

                view! {
                    <>
                        <div class="flex items-center justify-between gap-2 text-[12px] font-semibold font-sans text-text-strong">
                            <span>"Guest memory"</span>
                            <span class="font-mono font-normal text-[11.5px] text-text-muted">
                                {header_mem}
                            </span>
                        </div>

                        {if has_guest_mem {
                            view! {
                                <>
                                    <div
                                        class="flex w-full h-2 rounded bg-bar-track overflow-hidden gap-px"
                                        role="img"
                                        aria-label="Guest memory breakdown"
                                    >
                                        <span class=anon_bar_cls style=width_style(anon_pct)></span>
                                        <span class="bg-review h-full" style=width_style(cache_pct)></span>
                                        <span class="bg-live h-full" style=width_style(tmpfs_pct)></span>
                                        <span class="bg-text-faint h-full" style=width_style(balloon_pct)></span>
                                    </div>
                                    <div class="flex flex-col gap-1.5 text-[11.5px]">
                                        <MemoryKvRow swatch=anon_swatch_cls label="Anon" value=format_optional_bytes(record.guest_anon_bytes) />
                                        <MemoryKvRow swatch="w-1.5 h-1.5 rounded-[2px] bg-review flex-none" label="Cache" value=format_optional_bytes(record.guest_cache_bytes) />
                                        <MemoryKvRow swatch="w-1.5 h-1.5 rounded-[2px] bg-live flex-none" label="tmpfs" value=format_optional_bytes(record.guest_tmpfs_bytes) />
                                        <MemoryKvRow swatch="w-1.5 h-1.5 rounded-[2px] bg-text-faint flex-none" label="Balloon held" value=format_optional_bytes(record.guest_balloon_held_bytes) />
                                        <MemoryKvRow swatch="w-1.5 h-1.5 rounded-[2px] bg-bar-track flex-none" label="Launched" value=format_optional_bytes(record.guest_mem_launched_bytes) />
                                    </div>
                                </>
                            }
                            .into_any()
                        } else {
                            view! {
                                <div class="flex flex-col gap-1.5 text-[11.5px]">
                                    <p class="font-sans text-[12px] text-text-muted">"Guest memory telemetry unavailable."</p>
                                    <div class="flex items-center justify-between gap-2">
                                        <span class="text-text-muted font-sans">"Host RSS"</span>
                                        <span class="text-text-strong font-medium">{format_optional_bytes(record.host_rss_bytes)}</span>
                                    </div>
                                    {record.host_pss_bytes.map(|pss| view! {
                                        <div class="flex items-center justify-between gap-2">
                                            <span class="text-text-muted font-sans">"Host PSS"</span>
                                            <span class="text-text-strong font-medium">{format_bytes(pss)}</span>
                                        </div>
                                    })}
                                    {record.host_shared_bytes.map(|shared| view! {
                                        <div class="flex items-center justify-between gap-2">
                                            <span class="text-text-muted font-sans">"Host Shared"</span>
                                            <span class="text-text-strong font-medium">{format_bytes(shared)}</span>
                                        </div>
                                    })}
                                </div>
                            }
                            .into_any()
                        }}
                    </>
                }
                .into_any()
            }}
        </div>
    }
}

#[component]
fn MemoryKvRow(swatch: &'static str, label: &'static str, value: String) -> impl IntoView {
    view! {
        <div class="flex items-center justify-between gap-2 min-w-0">
            <span class="inline-flex items-center gap-1.5 text-text-muted font-sans truncate">
                <span class=swatch></span>
                <span class="truncate">{label}</span>
            </span>
            <span class="text-text-strong font-medium whitespace-nowrap">{value}</span>
        </div>
    }
}

#[component]
fn GuestProcessesCard(vm: Memo<Option<VmObservabilityRecord>>) -> impl IntoView {
    view! {
        <div class="rounded-[10px] bg-surface shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] p-3 flex flex-col gap-2 min-w-0 tabular-nums">
            <div class="flex items-center justify-between gap-2 text-[12px] font-semibold text-text-strong">
                <span>"Top guest processes"</span>
                <span class="text-[11px] font-normal text-text-muted">"Resident"</span>
            </div>

            {move || {
                let Some(record) = vm.get() else {
                    return ().into_any();
                };
                if record.top_processes.is_empty() {
                    return view! {
                        <p class="text-[12px] text-text-muted">"No guest process data available."</p>
                    }
                    .into_any();
                }
                let rows = record
                    .top_processes
                    .into_iter()
                    .take(3)
                    .map(|proc_entry| {
                        view! {
                            <div class="flex items-center justify-between gap-2 text-[12px] font-mono min-w-0">
                                <span class="inline-flex items-center gap-1.5 min-w-0 truncate text-text">
                                    <span class="text-text-faint flex-none">{proc_entry.pid}</span>
                                    <span class="truncate font-medium text-text-strong">{proc_entry.name}</span>
                                </span>
                                <span class="text-text-muted whitespace-nowrap flex-none">
                                    {format_bytes(proc_entry.resident_bytes)}
                                </span>
                            </div>
                        }
                    })
                    .collect_view();

                view! {
                    <div class="flex flex-col gap-1.5">{rows}</div>
                }
                .into_any()
            }}

            {move || {
                vm.with(|rec| {
                    let record = rec.as_ref()?;
                    let (used, total) = (record.store_used_bytes?, record.store_total_bytes?);
                    if total == 0 {
                        return None;
                    }
                    let pct = ratio_percent(used, total);
                    let bar_cls = if pct >= STORE_WARN_PERCENT {
                        "bg-warn h-full"
                    } else {
                        "bg-info h-full"
                    };
                    Some(view! {
                        <div class="mt-auto pt-2 border-t border-divider flex flex-col gap-1 font-mono tabular-nums">
                            <div class="flex items-center justify-between gap-2 text-[11.5px]">
                                <span class="text-text-muted">"/nix/.rw-store"</span>
                                <span class="text-text-strong font-medium whitespace-nowrap">
                                    {format!("{} / {}", format_bytes(used), format_bytes(total))}
                                </span>
                            </div>
                            <div
                                class="flex w-full h-1.5 rounded bg-bar-track overflow-hidden"
                                role="meter"
                                aria-label="Writable store usage"
                                aria-valuemin="0"
                                aria-valuemax="100"
                                aria-valuenow=format!("{pct:.0}")
                            >
                                <span class=bar_cls style=width_style(pct)></span>
                            </div>
                        </div>
                    })
                })
            }}
        </div>
    }
}

#[component]
fn SubsystemsCard(vm: Memo<Option<VmObservabilityRecord>>) -> impl IntoView {
    let check_count =
        Memo::new(move |_| vm.with(|rec| rec.as_ref().map_or(0, |item| item.subsystems.len())));

    view! {
        <div class="rounded-[10px] bg-surface shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] p-3 flex flex-col gap-2 min-w-0">
            <div class="flex items-center justify-between gap-2 text-[12px] font-semibold text-text-strong">
                <span>"Subsystems"</span>
                <span class="text-[11px] font-normal text-text-muted">
                    {move || pluralize(check_count.get(), "check", "checks")}
                </span>
            </div>

            {move || {
                let Some(record) = vm.get() else {
                    return ().into_any();
                };
                let rows = record
                    .subsystems
                    .into_iter()
                    .map(|check| {
                        let (row_cls, detail_cls, state_badge) = match check.state {
                            SubsystemStateWire::Ok => (
                                "flex items-center justify-between gap-2 text-[12px] rounded-md px-2 py-1 min-w-0",
                                "text-live truncate text-[11.5px]",
                                view! { <IconCheck class="!w-3.5 !h-3.5 text-live flex-none" /> }.into_any(),
                            ),
                            SubsystemStateWire::Warn => (
                                "flex items-center justify-between gap-2 text-[12px] rounded-md px-2 py-1 bg-warn-bg shadow-[inset_0_0_0_1px_var(--warn-ring)] min-w-0",
                                "text-warn truncate text-[11.5px]",
                                view! { <IconAlertCircle class="!w-3.5 !h-3.5 text-warn flex-none" /> }.into_any(),
                            ),
                            SubsystemStateWire::Failed => (
                                "flex items-center justify-between gap-2 text-[12px] rounded-md px-2 py-1 bg-danger-bg shadow-[inset_0_0_0_1px_var(--danger-ring)] min-w-0",
                                "text-danger-text truncate text-[11.5px] font-medium",
                                view! { <IconCircleX class="!w-3.5 !h-3.5 text-danger-text flex-none" /> }.into_any(),
                            ),
                            SubsystemStateWire::Unknown => (
                                "flex items-center justify-between gap-2 text-[12px] rounded-md px-2 py-1 min-w-0",
                                "text-text-muted truncate text-[11.5px]",
                                view! { <IconSquareDashed class="!w-3.5 !h-3.5 text-text-faint flex-none" /> }.into_any(),
                            ),
                        };
                        let detail_title = check.detail.clone();
                        view! {
                            <div class=row_cls>
                                <span class="inline-flex items-center gap-1.5 font-mono text-text-strong flex-none">
                                    {state_badge}
                                    <span>{subsystem_label(check.kind)}</span>
                                </span>
                                <span class=detail_cls title=detail_title>{check.detail}</span>
                            </div>
                        }
                    })
                    .collect_view();

                view! {
                    <div class="flex flex-col gap-1">{rows}</div>
                }
                .into_any()
            }}
        </div>
    }
}

#[component]
fn DiagnosticLinesBox(vm: Memo<Option<VmObservabilityRecord>>) -> impl IntoView {
    view! {
        <div class="rounded-[10px] bg-canvas shadow-[inset_0_0_0_1px_var(--danger-ring)] overflow-hidden min-w-0">
            <div class="flex items-center justify-between gap-2 px-3 py-2 bg-surface border-b border-border text-[12px] font-semibold text-text">
                <span class="font-mono">"serial.log"</span>
                <span class="inline-flex items-center h-5 px-1.5 rounded-md bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] text-[11px] font-semibold">
                    "Kernel alert"
                </span>
            </div>
            <pre class="m-0 px-3 py-2.5 font-mono text-[11.5px] leading-[1.55] text-danger-text overflow-x-auto whitespace-pre-wrap break-words">
                {move || {
                    vm.with(|rec| {
                        rec.as_ref()
                            .map_or_else(String::new, |item| item.diagnostic_lines.join("\n"))
                    })
                }}
            </pre>
        </div>
    }
}

#[component]
fn DrawerFooter(
    vm_id: String,
    vm: Memo<Option<VmObservabilityRecord>>,
    armed_stop: RwSignal<Option<String>>,
    stopping_ids: RwSignal<HashSet<String>>,
    on_jump: Callback<VmJumpAction>,
    on_stop: Callback<(String, Option<String>)>,
    show_toast: Callback<(String, bool)>,
) -> impl IntoView {
    let access = use_context::<AccessCtx>();
    let copied = RwSignal::new(false);
    let copied_timer = StoredValue::new_local(Option::<TimeoutHandle>::None);
    on_cleanup(move || {
        copied_timer.update_value(|slot| {
            if let Some(handle) = slot.take() {
                handle.clear();
            }
        });
    });

    let armed_id = vm_id.clone();
    let is_armed =
        Memo::new(move |_| armed_stop.with(|armed| armed.as_deref() == Some(armed_id.as_str())));

    let stop_check_id = vm_id.clone();
    let is_stopping = Memo::new(move |_| stopping_ids.with(|set| set.contains(&stop_check_id)));

    let copy_diagnostics = move || {
        let Some(record) = vm.get_untracked() else {
            return;
        };
        let payload = format_diagnostics_report(&record);
        spawn_local(async move {
            let Some(window) = web_sys::window() else {
                show_toast.run((String::from("Browser window is unavailable"), true));
                return;
            };
            match write_text_to_clipboard(&window, &payload).await {
                Ok(()) => {
                    if copied.is_disposed() {
                        return;
                    }
                    copied.set(true);
                    copied_timer.update_value(|slot| {
                        if let Some(previous) = slot.take() {
                            previous.clear();
                        }
                        if let Ok(handle) = set_timeout_with_handle(
                            move || {
                                if !copied.is_disposed() {
                                    copied.set(false);
                                }
                            },
                            COPIED_FEEDBACK_DURATION,
                        ) {
                            *slot = Some(handle);
                        }
                    });
                }
                Err(err) => {
                    err.report();
                    show_toast.run((String::from("Could not copy diagnostics"), true));
                }
            }
        });
    };

    view! {
        {move || {
            let record = vm.get()?;
            let mut parts: Vec<String> = Vec::new();
            if let Some(pid) = record.pid {
                parts.push(format!("Host PID {pid}"));
            }
            if let Some(version) = &record.launcher_version {
                parts.push(version.clone());
            }
            if let Some(uptime) = record.uptime_seconds {
                parts.push(format!("up {}", format_uptime(uptime)));
            }
            let meta_line = parts.join(" · ");
            let is_unresponsive = record.health == VmHealthStatusWire::Unresponsive;
            let can_stop = can_stop_vm_record(access, &record);
            let project_id = record.project_id.clone();
            let arm_vm_id = vm_id.clone();
            let stop_vm_id = vm_id.clone();
            let jump = (!is_unresponsive)
                .then(|| resolve_jump_action(&record))
                .flatten();

            Some(view! {
                <div class="flex items-center justify-between gap-2.5 flex-wrap pt-0.5">
                    <span class="font-mono tabular-nums text-[12px] text-text-muted break-all">{meta_line}</span>
                    <div class="flex items-center gap-1.5 flex-wrap">
                        {if is_unresponsive {
                            view! {
                                <>
                                    <button
                                        type="button"
                                        class=format!("{BTN} !min-h-8 max-md:!min-h-11 !px-2.5 !text-[12.5px]")
                                        on:click=move |_| copy_diagnostics()
                                    >
                                        {move || if copied.get() {
                                            view! {
                                                <>
                                                    <IconCheck class="!w-3.5 !h-3.5 text-live" />
                                                    <span>"Copied"</span>
                                                </>
                                            }
                                            .into_any()
                                        } else {
                                            view! {
                                                <>
                                                    <IconCopy class="!w-3.5 !h-3.5" />
                                                    <span>"Copy diagnostics"</span>
                                                </>
                                            }
                                            .into_any()
                                        }}
                                    </button>
                                    {if is_stopping.get() {
                                        view! {
                                            <button
                                                type="button"
                                                disabled=true
                                                class=format!("{BTN_DANGER} !min-h-8 max-md:!min-h-11 !px-2.5 !text-[12.5px]")
                                            >
                                                "Stopping…"
                                            </button>
                                        }
                                        .into_any()
                                    } else if !can_stop {
                                        ().into_any()
                                    } else if is_armed.get() {
                                        view! {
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
                                        .into_any()
                                    } else {
                                        view! {
                                            <button
                                                type="button"
                                                class="inline-flex items-center justify-center gap-1.5 min-h-8 max-md:min-h-11 px-2.5 rounded-[9px] font-semibold text-[12.5px] whitespace-nowrap bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger)] hover:opacity-90 transition-opacity cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
                                                on:click=move |event| {
                                                    event.stop_propagation();
                                                    armed_stop.set(Some(arm_vm_id.clone()));
                                                }
                                            >
                                                <IconStop class="!w-3 !h-3" />
                                                <span>"Stop"</span>
                                            </button>
                                        }
                                        .into_any()
                                    }}
                                </>
                            }
                            .into_any()
                        } else {
                            jump.map(|(label, action)| {
                                let icon = if action.is_chat() {
                                    view! { <IconMessageSquare class="!w-3.5 !h-3.5" /> }.into_any()
                                } else {
                                    view! { <IconTerminal class="!w-3.5 !h-3.5" /> }.into_any()
                                };
                                view! {
                                    <button
                                        type="button"
                                        class=format!("{BTN} !min-h-8 max-md:!min-h-11 !px-2.5 !text-[12.5px]")
                                        on:click=move |_| on_jump.run(action.clone())
                                    >
                                        {icon}
                                        <span>{label}</span>
                                    </button>
                                }
                            })
                            .into_any()
                        }}
                    </div>
                </div>
            })
        }}
    }
}

fn format_diagnostics_report(record: &VmObservabilityRecord) -> String {
    let mut lines = Vec::new();
    lines.push(format!("VM: {}", record.id));
    if let Some(project) = &record.project_name {
        if let Some(branch) = &record.branch {
            lines.push(format!("Workspace: {project} ({branch})"));
        } else {
            lines.push(format!("Workspace: {project}"));
        }
    } else if let Some(scratch) = &record.scratch_name {
        lines.push(format!("Workspace: {scratch} (scratch)"));
    }
    if let Some(pid) = record.pid {
        lines.push(format!("Host PID: {pid}"));
    }
    if let Some(version) = &record.launcher_version {
        lines.push(format!("Launcher: {version}"));
    }
    if let Some(uptime) = record.uptime_seconds {
        lines.push(format!("Uptime: {}", format_uptime(uptime)));
    }
    lines.push(format!(
        "Health: {:?} — {}",
        record.health, record.health_summary
    ));
    if !record.subsystems.is_empty() {
        lines.push(String::from("Subsystems:"));
        for check in &record.subsystems {
            lines.push(format!(
                "  - {} ({:?}): {}",
                subsystem_label(check.kind),
                check.state,
                check.detail
            ));
        }
    }
    if !record.diagnostic_lines.is_empty() {
        lines.push(String::from("serial.log:"));
        lines.extend(record.diagnostic_lines.iter().cloned());
    }
    lines.join("\n")
}
