// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    HostCpuVitals, HostDiskVitals, HostMemoryVitals, HostNetworkVitals, HostSystemPill,
    VitalsHistoryPoint,
};
use leptos::prelude::*;

use super::format::{
    format_bytes, format_bytes_compact, format_compact_count, format_freq_mhz, format_psi,
    format_rate, format_uptime, format_whole_percent, ratio_percent, split_rate, width_style,
};
use super::sparkline::{DualSparkline, SingleSparkline, normalize_u64_pair};
use super::stream::DashboardSignals;
use super::thresholds::{CPU_TEMP_WARN_CELSIUS, PSI_WARN_PERCENT};
use crate::icons::{
    IconActivity, IconAlertCircle, IconArrowDown, IconArrowUp, IconCpu, IconHardDrive,
    IconMemoryStick, IconZap,
};
use crate::theme::ThemeMode;

const THROUGHPUT_SPARK_FLOOR_BPS: u64 = 64 * 1024;
pub(super) const PILL_BAR_CLS: &str =
    "rounded-[13px] overflow-hidden bg-surface border border-border";
pub(super) const PILL_CELL_BASE_CLS: &str = "flex-1 basis-[140px] min-w-0 border-r border-b border-divider px-4 py-2.5 max-md:px-3 flex flex-col";
pub(super) const VITALS_GRID_CLS: &str =
    "grid grid-cols-1 @[36rem]:grid-cols-2 @[56rem]:grid-cols-4 gap-3 max-md:gap-2.5";
pub(super) const CARD_BASE: &str = "rounded-[14px] bg-card-bg shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] px-3.5 pt-3 pb-3 flex flex-col gap-2 min-w-0";

#[derive(Debug, Clone, Copy, PartialEq)]
struct MemorySegments {
    vms_bytes: u64,
    host_active_bytes: u64,
    cache_bytes: u64,
    free_bytes: u64,
    vms_percent: f64,
    host_active_percent: f64,
    cache_percent: f64,
    pressure_avg10: f64,
}

#[component]
pub(super) fn HostSystemPillBar(system: RwSignal<HostSystemPill>) -> impl IntoView {
    let has_oom = Memo::new(move |_| system.with(|pill| pill.oom_kill_count > 0));

    view! {
        <section
            aria-label="Host kernel counters"
            class=PILL_BAR_CLS
        >
            <div class="flex flex-wrap -mr-px -mb-px">
                <PillCell
                    label="Uptime"
                    value=Signal::derive(move || system.with(|pill| format_uptime(pill.uptime_seconds)))
                    tone=PillTone::Neutral
                />
                <PillCell
                    label="Threads"
                    value=Signal::derive(move || {
                        system.with(|pill| {
                            format!(
                                "{}/{}",
                                pill.running_threads,
                                format_compact_count(pill.total_threads)
                            )
                        })
                    })
                    tone=PillTone::Neutral
                />
                <PillCell
                    label="Processes"
                    value=Signal::derive(move || system.with(|pill| format_compact_count(pill.process_count)))
                    tone=PillTone::Neutral
                />
                <PillCell
                    label="Last PID"
                    value=Signal::derive(move || system.with(|pill| format_compact_count(pill.last_pid)))
                    tone=PillTone::Neutral
                />
                <PillCell
                    label="KSM saved"
                    value=Signal::derive(move || system.with(|pill| format_bytes(pill.ksm_saved_bytes)))
                    tone=PillTone::Live
                />
                <Show when=move || has_oom.get()>
                    <PillCell
                        label="OOM kills"
                        value=Signal::derive(move || system.with(|pill| pill.oom_kill_count.to_string()))
                        tone=PillTone::Danger
                    />
                </Show>
            </div>
        </section>
    }
}

#[derive(Clone, Copy)]
enum PillTone {
    Neutral,
    Live,
    Danger,
}

#[component]
fn PillCell(label: &'static str, value: Signal<String>, tone: PillTone) -> impl IntoView {
    let (bg_cls, val_cls) = match tone {
        PillTone::Neutral => ("bg-surface", "text-text-strong"),
        PillTone::Live => ("bg-live-bg", "text-live"),
        PillTone::Danger => ("bg-danger-bg", "text-danger-text"),
    };

    view! {
        <div class=format!("{bg_cls} {PILL_CELL_BASE_CLS} gap-0.5")>
            <span class="text-[12px] font-medium text-text-muted truncate">{label}</span>
            <span class=format!("font-mono tabular-nums text-[15.5px] max-md:text-[14.5px] font-semibold tracking-[-0.015em] truncate {val_cls}")>
                {move || value.get()}
            </span>
        </div>
    }
}

#[component]
pub(super) fn HostVitalsGrid(
    signals: DashboardSignals,
    theme: ReadSignal<ThemeMode>,
) -> impl IntoView {
    let pressure_vms = Memo::new(move |_| signals.attention.with(|sum| sum.pressure_vms));

    let cpu_series = Signal::derive(move || {
        signals.history.with(|points| {
            points
                .iter()
                .map(|point| point.cpu_percent)
                .collect::<Vec<f64>>()
        })
    });
    let mem_series = Signal::derive(move || {
        signals.history.with(|points| {
            points
                .iter()
                .map(|point| point.memory_percent)
                .collect::<Vec<f64>>()
        })
    });
    let net_series = Signal::derive(move || {
        signals.history.with(|points| {
            let rx: Vec<u64> = points.iter().map(|point| point.net_rx_bps).collect();
            let tx: Vec<u64> = points.iter().map(|point| point.net_tx_bps).collect();
            normalize_u64_pair(&rx, &tx, THROUGHPUT_SPARK_FLOOR_BPS)
        })
    });
    let disk_series = Signal::derive(move || {
        signals.history.with(|points| {
            let read: Vec<u64> = points.iter().map(|point| point.disk_read_bps).collect();
            let write: Vec<u64> = points.iter().map(|point| point.disk_write_bps).collect();
            normalize_u64_pair(&read, &write, THROUGHPUT_SPARK_FLOOR_BPS)
        })
    });

    let cpu_tooltip = history_tooltip(signals.history, format_cpu_history_tooltip);
    let mem_tooltip = history_tooltip(signals.history, format_memory_history_tooltip);
    let net_tooltip = history_tooltip(signals.history, format_network_history_tooltip);
    let disk_tooltip = history_tooltip(signals.history, format_disk_history_tooltip);
    let history_capacity = signals.history_capacity.read_only();

    view! {
        <section
            aria-label="Host vitals"
            class=VITALS_GRID_CLS
        >
            <CpuVitalCard
                cpu=signals.cpu
                series=cpu_series
                history_capacity=history_capacity
                tooltip_for=cpu_tooltip
                theme=theme
            />
            <MemoryVitalCard
                memory=signals.memory
                pressure_vms=pressure_vms
                series=mem_series
                history_capacity=history_capacity
                tooltip_for=mem_tooltip
                theme=theme
            />
            <NetworkVitalCard
                network=signals.network
                series=net_series
                history_capacity=history_capacity
                tooltip_for=net_tooltip
                theme=theme
            />
            <DiskVitalCard
                disk=signals.disk
                series=disk_series
                history_capacity=history_capacity
                tooltip_for=disk_tooltip
                theme=theme
            />
        </section>
    }
}

fn history_tooltip(
    history: RwSignal<Vec<VitalsHistoryPoint>>,
    format_point: fn(&VitalsHistoryPoint) -> String,
) -> Callback<usize, Option<String>> {
    Callback::new(move |index: usize| history.with(|points| points.get(index).map(format_point)))
}

fn format_cpu_history_tooltip(point: &VitalsHistoryPoint) -> String {
    let pct = format_whole_percent(point.cpu_percent);
    match point.cpu_temp_celsius.filter(|temp| temp.is_finite()) {
        Some(temp) => format!("{pct}% · {temp:.0} °C"),
        None => format!("{pct}%"),
    }
}

fn format_memory_history_tooltip(point: &VitalsHistoryPoint) -> String {
    let pct = format_whole_percent(point.memory_percent);
    format!("{pct}% · {}", format_bytes(point.memory_used_bytes))
}

fn format_network_history_tooltip(point: &VitalsHistoryPoint) -> String {
    format!(
        "↓ {} · ↑ {}",
        format_rate(point.net_rx_bps),
        format_rate(point.net_tx_bps)
    )
}

fn format_disk_history_tooltip(point: &VitalsHistoryPoint) -> String {
    format!(
        "R {} · W {}",
        format_rate(point.disk_read_bps),
        format_rate(point.disk_write_bps)
    )
}

#[component]
fn CpuVitalCard(
    cpu: RwSignal<HostCpuVitals>,
    series: Signal<Vec<f64>>,
    history_capacity: ReadSignal<u32>,
    tooltip_for: Callback<usize, Option<String>>,
    theme: ReadSignal<ThemeMode>,
) -> impl IntoView {
    let is_hot = Memo::new(move |_| {
        cpu.with(|data| {
            data.temp_celsius
                .is_some_and(|temp| temp >= CPU_TEMP_WARN_CELSIUS)
        })
    });

    view! {
        <article class=CARD_BASE>
            <div class="flex items-center justify-between gap-1.5 min-w-0">
                <div class="flex items-center gap-1.5 min-w-0">
                    <IconCpu class="text-warn" />
                    <span class="text-[13px] font-semibold text-text truncate">"CPU"</span>
                </div>
                <Show when=move || is_hot.get()>
                    <span class="inline-flex items-center gap-1 h-5 px-1.5 rounded-md bg-warn-bg text-warn shadow-[inset_0_0_0_1px_var(--warn-ring)] text-[11px] font-semibold whitespace-nowrap">
                        <IconAlertCircle class="!w-3 !h-3" />
                        <span>"Hot"</span>
                    </span>
                </Show>
            </div>

            <div class="flex items-end justify-between gap-2 min-w-0 tabular-nums">
                <div class="inline-flex items-baseline gap-1 leading-none min-w-0">
                    <span class="font-display text-[32px] max-md:text-[30px] font-normal tracking-[-0.03em] text-text-strong">
                        {move || cpu.with(|data| format_whole_percent(data.usage_percent))}
                    </span>
                    <span class="font-display text-[13.5px] font-medium text-text-muted">"%"</span>
                </div>
                <div class="flex flex-col items-end gap-0.5 text-[12px] leading-[1.3] min-w-0 font-mono tabular-nums">
                    {move || {
                        cpu.with(|data| {
                            data.freq_mhz.map(|mhz| {
                                view! {
                                    <span class="inline-flex items-center gap-1 whitespace-nowrap text-text font-medium">
                                        <IconZap class="!w-3 !h-3 text-info" />
                                        <span>{format_freq_mhz(mhz)}</span>
                                    </span>
                                }
                            })
                        })
                    }}
                    {move || {
                        cpu.with(|data| {
                            data.temp_celsius.map(|temp| {
                                let cls = if temp >= CPU_TEMP_WARN_CELSIUS {
                                    "whitespace-nowrap font-medium text-warn"
                                } else {
                                    "whitespace-nowrap text-text-muted"
                                };
                                view! { <span class=cls>{format!("{temp:.0} °C")}</span> }
                            })
                        })
                    }}
                </div>
            </div>

            <SingleSparkline
                values=series
                history_capacity=history_capacity
                max_value=100.0
                stroke_var="--warn"
                theme=theme
                aria_label="CPU usage trend"
                tooltip_for=tooltip_for
            />

            <div class="mt-auto pt-1 flex items-center justify-between gap-2 text-[11px] text-text-muted font-mono tabular-nums">
                <span>{move || cpu.with(|data| format!("{} cores", data.core_count))}</span>
                <span class=move || {
                    if cpu.with(|data| data.pressure_avg10 >= PSI_WARN_PERCENT) {
                        "text-warn font-medium"
                    } else {
                        "text-text-muted"
                    }
                }>
                    {move || cpu.with(|data| format!("PSI {}", format_psi(data.pressure_avg10)))}
                </span>
            </div>
        </article>
    }
}

#[component]
fn MemoryVitalCard(
    memory: RwSignal<HostMemoryVitals>,
    pressure_vms: Memo<usize>,
    series: Signal<Vec<f64>>,
    history_capacity: ReadSignal<u32>,
    tooltip_for: Callback<usize, Option<String>>,
    theme: ReadSignal<ThemeMode>,
) -> impl IntoView {
    let has_ksm = Memo::new(move |_| memory.with(|data| data.ksm_saved_bytes > 0));

    view! {
        <article class=CARD_BASE>
            <div class="flex items-center justify-between gap-1.5 min-w-0 flex-wrap">
                <div class="flex items-center gap-1.5 min-w-0">
                    <IconMemoryStick class="text-info" />
                    <span class="text-[13px] font-semibold text-text truncate">"Memory"</span>
                </div>
                <div class="flex items-center gap-1 flex-wrap justify-end">
                    <Show when=move || has_ksm.get()>
                        <span class="inline-flex items-center h-5 px-1.5 rounded-md bg-live-bg text-live shadow-[inset_0_0_0_1px_var(--live-ring)] text-[11px] font-semibold font-mono tabular-nums whitespace-nowrap">
                            {move || memory.with(|data| format!("KSM {}", format_bytes_compact(data.ksm_saved_bytes)))}
                        </span>
                    </Show>
                    <Show when=move || pressure_vms.get() != 0>
                        <span class="inline-flex items-center gap-1 h-5 px-1.5 rounded-md bg-warn-bg text-warn shadow-[inset_0_0_0_1px_var(--warn-ring)] text-[11px] font-semibold whitespace-nowrap">
                            <IconAlertCircle class="!w-3 !h-3" />
                            <span>{move || format!("{} pressure", pressure_vms.get())}</span>
                        </span>
                    </Show>
                </div>
            </div>

            <div class="flex items-end justify-between gap-2 min-w-0 tabular-nums">
                <div class="inline-flex items-baseline gap-1 leading-none min-w-0">
                    <span class="font-display text-[32px] max-md:text-[30px] font-normal tracking-[-0.03em] text-text-strong">
                        {move || memory.with(|data| format_whole_percent(data.percent))}
                    </span>
                    <span class="font-display text-[13.5px] font-medium text-text-muted">"%"</span>
                </div>
                <div class="flex flex-col items-end gap-0.5 text-[12px] leading-[1.3] min-w-0 font-mono tabular-nums">
                    <span class="whitespace-nowrap text-text font-medium">
                        {move || memory.with(|data| format_bytes(data.used_bytes))}
                    </span>
                    <span class="whitespace-nowrap text-text-muted">
                        {move || memory.with(|data| format!("{} total", format_bytes(data.total_bytes)))}
                    </span>
                </div>
            </div>

            <SingleSparkline
                values=series
                history_capacity=history_capacity
                max_value=100.0
                stroke_var="--info"
                theme=theme
                aria_label="Memory usage trend"
                tooltip_for=tooltip_for
            />

            <MemoryMicroBreakdown memory=memory />
        </article>
    }
}

#[component]
fn MemoryMicroBreakdown(memory: RwSignal<HostMemoryVitals>) -> impl IntoView {
    let breakdown = Memo::new(move |_| {
        memory.with(|data| {
            let total = data.total_bytes;
            let vms_bytes = data.vms_rss_bytes.min(data.used_bytes).min(total);
            let host_active_bytes = data
                .used_bytes
                .saturating_sub(vms_bytes)
                .min(total.saturating_sub(vms_bytes));
            let remaining = total.saturating_sub(vms_bytes.saturating_add(host_active_bytes));
            let cache_bytes = data.cache_bytes.min(remaining);
            let free_bytes = remaining.saturating_sub(cache_bytes);
            MemorySegments {
                vms_bytes,
                host_active_bytes,
                cache_bytes,
                free_bytes,
                vms_percent: ratio_percent(vms_bytes, total),
                host_active_percent: ratio_percent(host_active_bytes, total),
                cache_percent: ratio_percent(cache_bytes, total),
                pressure_avg10: data.pressure_avg10,
            }
        })
    });

    view! {
        <div class="mt-auto pt-0.5 flex flex-col gap-1.5 font-mono tabular-nums">
            <div
                class="flex w-full h-[5px] rounded-[3px] bg-bar-track overflow-hidden gap-px"
                role="img"
                aria-label="Host memory composition"
            >
                <span class="bg-info h-full" style=move || width_style(breakdown.get().vms_percent)></span>
                <span class="bg-text-muted h-full" style=move || width_style(breakdown.get().host_active_percent)></span>
                <span class="bg-review h-full" style=move || width_style(breakdown.get().cache_percent)></span>
            </div>
            <div class="grid grid-cols-2 gap-x-2 gap-y-0.5 text-[10.5px] text-text-muted">
                <span class="inline-flex items-center gap-1 min-w-0 truncate">
                    <span class="w-1.5 h-1.5 rounded-[2px] bg-info flex-none"></span>
                    <span class="truncate">{move || format!("VMs {}", format_bytes_compact(breakdown.get().vms_bytes))}</span>
                </span>
                <span class="inline-flex items-center gap-1 min-w-0 truncate">
                    <span class="w-1.5 h-1.5 rounded-[2px] bg-text-muted flex-none"></span>
                    <span class="truncate">{move || format!("Host {}", format_bytes_compact(breakdown.get().host_active_bytes))}</span>
                </span>
                <span class="inline-flex items-center gap-1 min-w-0 truncate">
                    <span class="w-1.5 h-1.5 rounded-[2px] bg-review flex-none"></span>
                    <span class="truncate">{move || format!("Cache {}", format_bytes_compact(breakdown.get().cache_bytes))}</span>
                </span>
                <span class="inline-flex items-center justify-between gap-1 min-w-0 truncate">
                    <span class="inline-flex items-center gap-1 min-w-0 truncate">
                        <span class="w-1.5 h-1.5 rounded-[2px] bg-bar-track flex-none"></span>
                        <span class="truncate">{move || format!("Free {}", format_bytes_compact(breakdown.get().free_bytes))}</span>
                    </span>
                </span>
            </div>
            <div class="flex items-center justify-between gap-2 text-[11px] text-text-muted">
                <span>"PSI avg10"</span>
                <span class=move || {
                    if breakdown.get().pressure_avg10 >= PSI_WARN_PERCENT {
                        "text-warn font-medium"
                    } else {
                        "text-text-muted"
                    }
                }>
                    {move || format_psi(breakdown.get().pressure_avg10)}
                </span>
            </div>
        </div>
    }
}

#[component]
fn NetworkVitalCard(
    network: RwSignal<HostNetworkVitals>,
    series: Signal<(Vec<f64>, Vec<f64>)>,
    history_capacity: ReadSignal<u32>,
    tooltip_for: Callback<usize, Option<String>>,
    theme: ReadSignal<ThemeMode>,
) -> impl IntoView {
    view! {
        <article class=CARD_BASE>
            <div class="flex items-center justify-between gap-1.5 min-w-0">
                <div class="flex items-center gap-1.5 min-w-0">
                    <IconActivity class="text-live" />
                    <span class="text-[13px] font-semibold text-text truncate">"Network"</span>
                </div>
                {move || {
                    if network.with(|data| data.connected) {
                        view! {
                            <span class="inline-flex items-center gap-1 h-5 px-1.5 rounded-md bg-live-bg text-live shadow-[inset_0_0_0_1px_var(--live-ring)] text-[11px] font-semibold whitespace-nowrap">
                                <span class="w-1.5 h-1.5 rounded-full bg-live"></span>
                                <span>"Connected"</span>
                            </span>
                        }
                        .into_any()
                    } else {
                        view! {
                            <span class="inline-flex items-center gap-1 h-5 px-1.5 rounded-md bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] text-[11px] font-semibold whitespace-nowrap">
                                <span class="w-1.5 h-1.5 rounded-full bg-danger"></span>
                                <span>"Offline"</span>
                            </span>
                        }
                        .into_any()
                    }
                }}
            </div>

            <div class="flex items-end justify-between gap-2 min-w-0 tabular-nums">
                <div class="inline-flex items-baseline gap-1 leading-none min-w-0">
                    {move || {
                        network.with(|data| if let Some(latency) = data.latency_ms {
                            view! {
                                <>
                                    <span class="font-display text-[32px] max-md:text-[30px] font-normal tracking-[-0.03em] text-text-strong">
                                        {format!("{latency:.0}")}
                                    </span>
                                    <span class="font-display text-[13.5px] font-medium text-text-muted">"ms"</span>
                                </>
                            }
                            .into_any()
                        } else {
                            let total_bps = data
                                .download_bytes_per_sec
                                .saturating_add(data.upload_bytes_per_sec);
                            let (value, unit) = split_rate(total_bps);
                            view! {
                                <>
                                    <span class="font-display text-[28px] max-md:text-[26px] font-normal tracking-[-0.03em] text-text-strong">
                                        {value}
                                    </span>
                                    <span class="font-display text-[12.5px] font-medium text-text-muted">{unit}</span>
                                </>
                            }
                            .into_any()
                        })
                    }}
                </div>
                <div class="flex flex-col items-end gap-0.5 text-[12px] leading-[1.3] min-w-0 font-mono tabular-nums">
                    <span class="inline-flex items-center gap-1 whitespace-nowrap text-live font-medium">
                        <IconArrowDown class="!w-3 !h-3" />
                        <span>{move || network.with(|data| format_rate(data.download_bytes_per_sec))}</span>
                    </span>
                    <span class="inline-flex items-center gap-1 whitespace-nowrap text-warn font-medium">
                        <IconArrowUp class="!w-3 !h-3" />
                        <span>{move || network.with(|data| format_rate(data.upload_bytes_per_sec))}</span>
                    </span>
                </div>
            </div>

            <DualSparkline
                series_pair=series
                history_capacity=history_capacity
                color_a="--live"
                color_b="--warn"
                theme=theme
                aria_label="Network traffic trend"
                tooltip_for=tooltip_for
            />

            <div class="mt-auto pt-1 flex items-center justify-between gap-2 text-[11px] text-text-muted font-mono tabular-nums">
                <span class="inline-flex items-center gap-2">
                    <span class="inline-flex items-center gap-1">
                        <span class="w-1.5 h-1.5 rounded-[2px] bg-live"></span>
                        <span>"RX"</span>
                    </span>
                    <span class="inline-flex items-center gap-1">
                        <span class="w-1.5 h-1.5 rounded-[2px] bg-warn"></span>
                        <span>"TX"</span>
                    </span>
                </span>
                <span>
                    {move || {
                        network.with(|data| match data.latency_ms {
                            Some(ms) => format!("RTT {ms:.1} ms"),
                            None => String::from("Throughput"),
                        })
                    }}
                </span>
            </div>
        </article>
    }
}

#[component]
fn DiskVitalCard(
    disk: RwSignal<HostDiskVitals>,
    series: Signal<(Vec<f64>, Vec<f64>)>,
    history_capacity: ReadSignal<u32>,
    tooltip_for: Callback<usize, Option<String>>,
    theme: ReadSignal<ThemeMode>,
) -> impl IntoView {
    view! {
        <article class=CARD_BASE>
            <div class="flex items-center justify-between gap-1.5 min-w-0">
                <div class="flex items-center gap-1.5 min-w-0">
                    <IconHardDrive class="text-review" />
                    <span class="text-[13px] font-semibold text-text truncate">"Disk I/O"</span>
                </div>
            </div>

            <div class="flex items-end justify-between gap-2 min-w-0 tabular-nums">
                <div class="inline-flex items-baseline gap-1 leading-none min-w-0">
                    <span class="font-display text-[32px] max-md:text-[30px] font-normal tracking-[-0.03em] text-text-strong">
                        {move || disk.with(|data| format_compact_count(data.iops))}
                    </span>
                    <span class="font-display text-[13.5px] font-medium text-text-muted">"IOPS"</span>
                </div>
                <div class="flex flex-col items-end gap-0.5 text-[12px] leading-[1.3] min-w-0 font-mono tabular-nums">
                    <span class="whitespace-nowrap text-info font-medium">
                        {move || disk.with(|data| format!("R {}", format_rate(data.read_bytes_per_sec)))}
                    </span>
                    <span class="whitespace-nowrap text-review font-medium">
                        {move || disk.with(|data| format!("W {}", format_rate(data.write_bytes_per_sec)))}
                    </span>
                </div>
            </div>

            <DualSparkline
                series_pair=series
                history_capacity=history_capacity
                color_a="--info"
                color_b="--review"
                theme=theme
                aria_label="Disk I/O trend"
                tooltip_for=tooltip_for
            />

            <div class="mt-auto pt-1 flex items-center justify-between gap-2 text-[11px] text-text-muted font-mono tabular-nums">
                <span class="inline-flex items-center gap-2">
                    <span class="inline-flex items-center gap-1">
                        <span class="w-1.5 h-1.5 rounded-[2px] bg-info"></span>
                        <span>"Read"</span>
                    </span>
                    <span class="inline-flex items-center gap-1">
                        <span class="w-1.5 h-1.5 rounded-[2px] bg-review"></span>
                        <span>"Write"</span>
                    </span>
                </span>
                <span class=move || {
                    if disk.with(|data| data.pressure_avg10 >= PSI_WARN_PERCENT) {
                        "text-warn font-medium"
                    } else {
                        "text-text-muted"
                    }
                }>
                    {move || disk.with(|data| format!("PSI {}", format_psi(data.pressure_avg10)))}
                </span>
            </div>
        </article>
    }
}
