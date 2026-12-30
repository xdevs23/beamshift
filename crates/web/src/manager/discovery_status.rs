// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{HarnessId, ModelDiscoveryStage, ModelDiscoveryStatusDto};
use leptos::prelude::*;

use crate::dom_events::update_rim_pointer;
use crate::manager::boot_status::{format_nix_summary, progress_percent};
use crate::styles::{PROGRESS_BAR_DETERMINATE, PROGRESS_BAR_INDETERMINATE, PROGRESS_RAIL, RimTone};

#[must_use]
pub fn format_discovery_stage_label<F>(
    status: Option<&ModelDiscoveryStatusDto>,
    target_harness: Option<&HarnessId>,
    harness_name: F,
) -> String
where
    F: Fn(&HarnessId) -> String,
{
    let Some(status) = status else {
        return String::from("Discovering models\u{2026}");
    };
    match status.stage {
        ModelDiscoveryStage::Preparing => String::from("Preparing discovery\u{2026}"),
        ModelDiscoveryStage::BuildingVm => String::from("Building virtual machine\u{2026}"),
        ModelDiscoveryStage::LaunchingVm => String::from("Starting virtual machine\u{2026}"),
        ModelDiscoveryStage::WaitingForAgent => String::from("Waiting for agent\u{2026}"),
        ModelDiscoveryStage::FetchingModels => {
            if let Some(harness) =
                target_harness.filter(|candidate| status.harnesses.contains(candidate))
            {
                format!("Fetching {} models\u{2026}", harness_name(harness))
            } else if status.harnesses.len() == 1 {
                format!(
                    "Fetching {} models\u{2026}",
                    harness_name(&status.harnesses[0])
                )
            } else {
                String::from("Fetching models\u{2026}")
            }
        }
        ModelDiscoveryStage::Unknown => String::from("Discovering models\u{2026}"),
    }
}

#[must_use]
pub fn format_discovery_detail(status: Option<&ModelDiscoveryStatusDto>) -> Option<String> {
    let status = status?;
    if status.stage == ModelDiscoveryStage::BuildingVm {
        return status.nix.as_ref().map(format_nix_summary);
    }
    None
}

fn progress_rail_class(progress_bps: Option<u16>) -> String {
    if progress_bps.is_some() {
        format!("{PROGRESS_RAIL} {PROGRESS_BAR_DETERMINATE}")
    } else {
        format!("{PROGRESS_RAIL} {PROGRESS_BAR_INDETERMINATE}")
    }
}

fn progress_css_value(progress_bps: Option<u16>) -> String {
    progress_bps.map_or_else(String::new, |bps| format!("{}%", progress_percent(bps)))
}

#[component]
pub fn ModelDiscoveryStatusCard(
    #[prop(into)] label: Signal<String>,
    #[prop(into)] detail: Signal<Option<String>>,
    #[prop(into)] progress_bps: Signal<Option<u16>>,
) -> impl IntoView {
    view! {
        <div class="relative w-full rounded-[10px] bg-well shadow-[inset_0_0_0_1px_var(--border)] overflow-hidden">
            <div class="px-3 py-2.5 flex flex-col gap-0.5 min-w-0">
                <span
                    class="bs-shimmer-live block text-[12.5px] font-medium truncate min-w-0"
                    title=move || label.get()
                >
                    {move || label.get()}
                </span>
                <Show when=move || detail.with(Option::is_some)>
                    <span
                        class="block text-[11px] leading-[1.35] text-text-muted font-mono tabular-nums truncate min-w-0"
                        title=move || detail.get().unwrap_or_default()
                    >
                        {move || detail.get().unwrap_or_default()}
                    </span>
                </Show>
            </div>
            <div
                class=move || progress_rail_class(progress_bps.get())
                style:--progress=move || progress_css_value(progress_bps.get())
                aria-hidden="true"
            ></div>
        </div>
    }
}

#[component]
pub fn ModelDiscoveryStatusStrip(
    #[prop(into)] label: Signal<String>,
    #[prop(into)] detail: Signal<Option<String>>,
    #[prop(into)] progress_bps: Signal<Option<u16>>,
) -> impl IntoView {
    view! {
        <div class="flex-none border-b border-divider bg-well/60 overflow-hidden">
            <div class="px-3.5 py-2 flex flex-col gap-0.5 min-w-0">
                <span
                    class="bs-shimmer-live block text-[12px] font-medium truncate min-w-0"
                    role="status"
                    aria-live="polite"
                    title=move || label.get()
                >
                    {move || label.get()}
                </span>
                <Show when=move || detail.with(Option::is_some)>
                    <span
                        class="block text-[11px] leading-[1.35] text-text-muted font-mono tabular-nums truncate min-w-0"
                        title=move || detail.get().unwrap_or_default()
                    >
                        {move || detail.get().unwrap_or_default()}
                    </span>
                </Show>
            </div>
            <div
                class=move || progress_rail_class(progress_bps.get())
                style:--progress=move || progress_css_value(progress_bps.get())
                aria-hidden="true"
            ></div>
        </div>
    }
}

#[component]
pub fn SettingsDiscoveryStatusBanner(
    #[prop(into)] label: Signal<String>,
    #[prop(into)] detail: Signal<Option<String>>,
    #[prop(into)] progress_bps: Signal<Option<u16>>,
) -> impl IntoView {
    view! {
        <div
            class="bs-rim-left max-w-[740px]"
            data-tone=RimTone::Info.as_data_tone()
            on:pointermove=move |event| update_rim_pointer(&event)
        >
            <div class="px-3 py-2 flex flex-col gap-0.5 min-w-0">
                <span
                    class="bs-shimmer-live block text-[12.2px] font-medium truncate min-w-0"
                    role="status"
                    aria-live="polite"
                    title=move || label.get()
                >
                    {move || label.get()}
                </span>
                <Show when=move || detail.with(Option::is_some)>
                    <span
                        class="block text-[11px] leading-[1.35] text-text-muted font-mono tabular-nums truncate min-w-0"
                        title=move || detail.get().unwrap_or_default()
                    >
                        {move || detail.get().unwrap_or_default()}
                    </span>
                </Show>
            </div>
            <div
                class=move || progress_rail_class(progress_bps.get())
                style:--progress=move || progress_css_value(progress_bps.get())
                aria-hidden="true"
            ></div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{
        HarnessId, InvalidHarnessId, ManagerNixProgressDto, ModelDiscoveryStage,
        ModelDiscoveryStatusDto,
    };

    use super::{
        format_discovery_detail, format_discovery_stage_label, progress_css_value,
        progress_rail_class,
    };
    use crate::styles::{PROGRESS_BAR_DETERMINATE, PROGRESS_BAR_INDETERMINATE};

    fn test_harness_name(id: &HarnessId) -> String {
        match id.as_str() {
            "cc" => String::from("Claude Code"),
            "pi" => String::from("Pi"),
            other => other.to_owned(),
        }
    }

    #[test]
    fn discovery_stage_labels_cover_vm_stages_and_fallback() -> Result<(), InvalidHarnessId> {
        let cc = HarnessId::parse("cc")?;

        assert_eq!(
            format_discovery_stage_label(None, None, test_harness_name),
            "Discovering models\u{2026}"
        );
        assert_eq!(
            format_discovery_stage_label(None, Some(&cc), test_harness_name),
            "Discovering models\u{2026}"
        );

        let unknown = ModelDiscoveryStatusDto {
            stage: ModelDiscoveryStage::Unknown,
            harnesses: vec![cc.clone()],
            nix: None,
            progress_bps: None,
        };
        assert_eq!(
            format_discovery_stage_label(Some(&unknown), Some(&cc), test_harness_name),
            "Discovering models\u{2026}"
        );

        let preparing = ModelDiscoveryStatusDto {
            stage: ModelDiscoveryStage::Preparing,
            harnesses: vec![cc.clone()],
            nix: None,
            progress_bps: ModelDiscoveryStage::Preparing.progress_bps(),
        };
        assert_eq!(
            format_discovery_stage_label(Some(&preparing), None, test_harness_name),
            "Preparing discovery\u{2026}"
        );

        let building = ModelDiscoveryStatusDto {
            stage: ModelDiscoveryStage::BuildingVm,
            harnesses: vec![cc.clone()],
            nix: Some(ManagerNixProgressDto {
                builds_done: 1,
                builds_expected: 3,
                active_derivation: Some(String::from("beamshift-vm")),
                active_phase: Some(String::from("buildPhase")),
                ..ManagerNixProgressDto::default()
            }),
            progress_bps: Some(3_400),
        };
        assert_eq!(
            format_discovery_stage_label(Some(&building), Some(&cc), test_harness_name),
            "Building virtual machine\u{2026}"
        );
        assert_eq!(
            format_discovery_detail(Some(&building)).as_deref(),
            Some("[1/3 built] building beamshift-vm (buildPhase)")
        );

        let launching = ModelDiscoveryStatusDto {
            stage: ModelDiscoveryStage::LaunchingVm,
            harnesses: vec![cc.clone()],
            nix: None,
            progress_bps: ModelDiscoveryStage::LaunchingVm.progress_bps(),
        };
        assert_eq!(
            format_discovery_stage_label(Some(&launching), None, test_harness_name),
            "Starting virtual machine\u{2026}"
        );
        assert_eq!(format_discovery_detail(Some(&launching)), None);

        let waiting = ModelDiscoveryStatusDto {
            stage: ModelDiscoveryStage::WaitingForAgent,
            harnesses: vec![cc],
            nix: None,
            progress_bps: ModelDiscoveryStage::WaitingForAgent.progress_bps(),
        };
        assert_eq!(
            format_discovery_stage_label(Some(&waiting), None, test_harness_name),
            "Waiting for agent\u{2026}"
        );
        Ok(())
    }

    #[test]
    fn discovery_fetching_labels_and_progress_rail_classes() -> Result<(), InvalidHarnessId> {
        let cc = HarnessId::parse("cc")?;
        let pi = HarnessId::parse("pi")?;

        let fetching_single = ModelDiscoveryStatusDto {
            stage: ModelDiscoveryStage::FetchingModels,
            harnesses: vec![cc.clone()],
            nix: None,
            progress_bps: ModelDiscoveryStage::FetchingModels.progress_bps(),
        };
        assert_eq!(
            format_discovery_stage_label(Some(&fetching_single), None, test_harness_name),
            "Fetching Claude Code models\u{2026}"
        );
        assert_eq!(
            format_discovery_stage_label(Some(&fetching_single), Some(&pi), test_harness_name),
            "Fetching Claude Code models\u{2026}"
        );

        let fetching_multi = ModelDiscoveryStatusDto {
            stage: ModelDiscoveryStage::FetchingModels,
            harnesses: vec![pi.clone(), cc.clone()],
            nix: None,
            progress_bps: ModelDiscoveryStage::FetchingModels.progress_bps(),
        };
        assert_eq!(
            format_discovery_stage_label(Some(&fetching_multi), None, test_harness_name),
            "Fetching models\u{2026}"
        );
        assert_eq!(
            format_discovery_stage_label(Some(&fetching_multi), Some(&pi), test_harness_name),
            "Fetching Pi models\u{2026}"
        );
        assert_eq!(
            format_discovery_stage_label(Some(&fetching_multi), Some(&cc), test_harness_name),
            "Fetching Claude Code models\u{2026}"
        );

        assert!(progress_rail_class(Some(3_400)).contains(PROGRESS_BAR_DETERMINATE));
        assert!(progress_rail_class(None).contains(PROGRESS_BAR_INDETERMINATE));
        assert_eq!(progress_css_value(Some(3_400)), "34%");
        assert_eq!(progress_css_value(None), "");
        Ok(())
    }
}
