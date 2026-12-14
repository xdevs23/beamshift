// SPDX-License-Identifier: AGPL-3.0-only

use leptos::prelude::*;

use super::attention::ATTENTION_GRID_CLS;
use super::vitals::{CARD_BASE, PILL_BAR_CLS, PILL_CELL_BASE_CLS, VITALS_GRID_CLS};
use super::vms::{VMS_CARD_SHELL_CLS, VMS_TABLE_HEADER_CLS, VMS_TABLE_ROW_CLS};

const SHIMMER_SOFT: &str = "rounded bg-hover motion-safe:animate-pulse";
const SHIMMER_STRONG: &str = "rounded-md bg-active motion-safe:animate-pulse";
const ATTENTION_SKELETON_TILE_CLS: &str = "rounded-xl bg-surface shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] px-3.5 py-2.5 max-md:px-3 max-md:py-2.5 flex items-center justify-between gap-2.5 min-w-0";

#[component]
pub(super) fn DashboardSkeleton() -> impl IntoView {
    view! {
        <div
            class="flex flex-col gap-4 max-md:gap-3.5 min-w-0"
            aria-busy="true"
            aria-label="Loading overview"
        >
            <SystemPillBarSkeleton />
            <HostVitalsGridSkeleton />
            <WorkspaceAttentionStripSkeleton />
            <RunningVmsSectionSkeleton />
        </div>
    }
}

#[component]
fn SystemPillBarSkeleton() -> impl IntoView {
    let widths = [
        ("w-12", "w-16"),
        ("w-14", "w-14"),
        ("w-16", "w-12"),
        ("w-14", "w-16"),
        ("w-16", "w-14"),
    ];

    view! {
        <section aria-hidden="true" class=PILL_BAR_CLS>
            <div class="flex flex-wrap -mr-px -mb-px">
                {widths
                    .into_iter()
                    .map(|(label_w, value_w)| {
                        view! {
                            <div class=format!("bg-surface {PILL_CELL_BASE_CLS} gap-1.5")>
                                <span class=format!("h-3.5 {label_w} {SHIMMER_SOFT}")></span>
                                <span class=format!("h-[21px] max-md:h-[19px] {value_w} {SHIMMER_STRONG}")></span>
                            </div>
                        }
                    })
                    .collect_view()}
            </div>
        </section>
    }
}

#[component]
fn HostVitalsGridSkeleton() -> impl IntoView {
    view! {
        <section aria-hidden="true" class=VITALS_GRID_CLS>
            <StandardVitalCardSkeleton title_width="w-10" />
            <MemoryVitalCardSkeleton />
            <StandardVitalCardSkeleton title_width="w-16" />
            <StandardVitalCardSkeleton title_width="w-14" />
        </section>
    }
}

#[component]
fn VitalCardHeaderSkeleton(title_width: &'static str) -> impl IntoView {
    view! {
        <div class="flex items-center justify-between gap-1.5 min-w-0 h-5">
            <div class="flex items-center gap-1.5 min-w-0">
                <span class=format!("w-4 h-4 rounded-sm flex-none {SHIMMER_STRONG}")></span>
                <span class=format!("h-3.5 {title_width} {SHIMMER_STRONG}")></span>
            </div>
            <span class=format!("h-5 w-14 rounded-md {SHIMMER_SOFT}")></span>
        </div>
    }
}

#[component]
fn VitalPrimaryRowSkeleton() -> impl IntoView {
    view! {
        <div class="flex items-end justify-between gap-2 min-w-0">
            <div class="inline-flex items-baseline gap-1.5 leading-none min-w-0">
                <span class=format!("h-8 max-md:h-[30px] w-14 {SHIMMER_STRONG}")></span>
                <span class=format!("h-3.5 w-6 {SHIMMER_SOFT}")></span>
            </div>
            <div class="flex flex-col items-end gap-1 min-w-0">
                <span class=format!("h-3.5 w-16 {SHIMMER_SOFT}")></span>
                <span class=format!("h-3.5 w-14 {SHIMMER_SOFT}")></span>
            </div>
        </div>
    }
}

#[component]
fn SparklineWellSkeleton() -> impl IntoView {
    view! {
        <div class="w-full h-[54px] rounded-lg bg-well shadow-[inset_0_0_0_1px_var(--border)] overflow-hidden">
            <div class="w-full h-full bg-hover motion-safe:animate-pulse"></div>
        </div>
    }
}

#[component]
fn StandardVitalCardSkeleton(title_width: &'static str) -> impl IntoView {
    view! {
        <article class=CARD_BASE>
            <VitalCardHeaderSkeleton title_width=title_width />
            <VitalPrimaryRowSkeleton />
            <SparklineWellSkeleton />
            <div class="mt-auto pt-1 flex items-center justify-between gap-2 h-5">
                <span class=format!("h-3 w-16 {SHIMMER_SOFT}")></span>
                <span class=format!("h-3 w-14 {SHIMMER_SOFT}")></span>
            </div>
        </article>
    }
}

#[component]
fn MemoryVitalCardSkeleton() -> impl IntoView {
    view! {
        <article class=CARD_BASE>
            <VitalCardHeaderSkeleton title_width="w-14" />
            <VitalPrimaryRowSkeleton />
            <SparklineWellSkeleton />
            <div class="mt-auto pt-0.5 flex flex-col gap-1.5">
                <div class="w-full h-[5px] rounded-[3px] bg-bar-track overflow-hidden motion-safe:animate-pulse"></div>
                <div class="grid grid-cols-2 gap-x-2 gap-y-1">
                    <span class=format!("h-3.5 w-14 {SHIMMER_SOFT}")></span>
                    <span class=format!("h-3.5 w-14 {SHIMMER_SOFT}")></span>
                    <span class=format!("h-3.5 w-16 {SHIMMER_SOFT}")></span>
                    <span class=format!("h-3.5 w-12 {SHIMMER_SOFT}")></span>
                </div>
                <div class="flex items-center justify-between gap-2 h-4">
                    <span class=format!("h-3 w-14 {SHIMMER_SOFT}")></span>
                    <span class=format!("h-3 w-10 {SHIMMER_SOFT}")></span>
                </div>
            </div>
        </article>
    }
}

#[component]
fn WorkspaceAttentionStripSkeleton() -> impl IntoView {
    let widths = [
        ("w-20", "w-24"),
        ("w-24", "w-20"),
        ("w-12", "w-24"),
        ("w-24", "w-16"),
    ];

    view! {
        <section aria-hidden="true" class=ATTENTION_GRID_CLS>
            {widths
                .into_iter()
                .map(|(label_w, primary_w)| {
                    view! {
                        <div class=ATTENTION_SKELETON_TILE_CLS>
                            <div class="flex flex-col gap-1.5 min-w-0">
                                <span class=format!("h-3.5 {label_w} {SHIMMER_SOFT}")></span>
                                <span class=format!("h-[19px] {primary_w} {SHIMMER_STRONG}")></span>
                            </div>
                            <span class=format!("w-3.5 h-3.5 rounded-sm flex-none max-md:hidden {SHIMMER_SOFT}")></span>
                        </div>
                    }
                })
                .collect_view()}
        </section>
    }
}

#[component]
fn RunningVmsSectionSkeleton() -> impl IntoView {
    view! {
        <section aria-hidden="true" class="flex flex-col gap-2.5 min-w-0">
            <div class="flex items-center justify-between gap-3 flex-wrap">
                <div class="flex items-center gap-2.5 flex-wrap">
                    <span class=format!("h-5 w-28 {SHIMMER_STRONG}")></span>
                    <div class="inline-flex items-center gap-1 p-[3px] rounded-[10px] bg-well shadow-[inset_0_0_0_1px_var(--border)]">
                        <span class=format!("h-7 w-14 rounded-[7px] {SHIMMER_STRONG}")></span>
                        <span class=format!("h-7 w-28 rounded-[7px] {SHIMMER_SOFT}")></span>
                        <span class=format!("h-7 w-18 rounded-[7px] {SHIMMER_SOFT}")></span>
                    </div>
                </div>
                <span class=format!("h-4 w-24 {SHIMMER_SOFT}")></span>
            </div>

            <div class=VMS_CARD_SHELL_CLS>
                <div class=VMS_TABLE_HEADER_CLS>
                    <span class=format!("h-3.5 w-28 {SHIMMER_SOFT}")></span>
                    <span class=format!("h-3.5 w-32 {SHIMMER_SOFT}")></span>
                    <span class=format!("h-3.5 w-24 {SHIMMER_SOFT}")></span>
                    <span class=format!("h-3.5 w-28 {SHIMMER_SOFT}")></span>
                    <span class=format!("h-3.5 w-14 ml-auto {SHIMMER_SOFT}")></span>
                </div>
                <div class="divide-y divide-divider">
                    <VmRowSkeleton />
                    <VmRowSkeleton />
                </div>
            </div>
        </section>
    }
}

#[component]
fn VmRowSkeleton() -> impl IntoView {
    view! {
        <div class=VMS_TABLE_ROW_CLS>
            <div class="flex items-start gap-2.5 min-w-0">
                <span class=format!("w-[22px] h-[22px] mt-0.5 rounded-md flex-none {SHIMMER_SOFT}")></span>
                <span class=format!("w-[26px] h-[26px] rounded-[7px] flex-none {SHIMMER_STRONG}")></span>
                <div class="min-w-0 flex-1 flex flex-col gap-1.5">
                    <span class=format!("h-4 w-32 {SHIMMER_STRONG}")></span>
                    <span class=format!("h-3 w-24 {SHIMMER_SOFT}")></span>
                </div>
            </div>

            <div class="flex flex-col gap-1.5 min-w-0">
                <span class=format!("h-5 w-20 rounded-md {SHIMMER_STRONG}")></span>
                <span class=format!("h-3 w-32 {SHIMMER_SOFT}")></span>
            </div>

            <div class="flex flex-col gap-1.5 min-w-0">
                <div class="flex items-baseline justify-between gap-2">
                    <span class=format!("h-4 w-16 {SHIMMER_STRONG}")></span>
                    <span class=format!("h-3 w-14 {SHIMMER_SOFT}")></span>
                </div>
                <div class="w-full h-[5px] rounded-[3px] bg-bar-track motion-safe:animate-pulse"></div>
            </div>

            <div class="flex flex-col gap-1.5 min-w-0">
                <span class=format!("h-3.5 w-24 {SHIMMER_STRONG}")></span>
                <span class=format!("h-3 w-28 {SHIMMER_SOFT}")></span>
            </div>

            <div class="flex items-center justify-end gap-1.5">
                <span class=format!("h-8 w-16 rounded-lg {SHIMMER_SOFT}")></span>
                <span class=format!("h-8 w-14 rounded-lg {SHIMMER_SOFT}")></span>
            </div>
        </div>
    }
}
