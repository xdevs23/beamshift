// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::llm::RequestKind;
use beamshift_contracts::{
    CuratedModelEntryDto, ModelCapabilitiesDto, format_context_window, format_pricing_per_million,
};
use leptos::prelude::*;

use crate::settings::tw;
use crate::styles::HSCROLL_ROW;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum CapabilityFilter {
    #[default]
    All,
    Vision,
    Pdf,
    Audio,
    Reasoning,
    Decision,
}

impl CapabilityFilter {
    pub(super) const ALL: &'static [Self] = &[
        Self::All,
        Self::Vision,
        Self::Pdf,
        Self::Audio,
        Self::Reasoning,
        Self::Decision,
    ];

    #[must_use]
    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Vision => "Vision",
            Self::Pdf => "PDF",
            Self::Audio => "Audio",
            Self::Reasoning => "Reasoning",
            Self::Decision => "Decision",
        }
    }
}

#[must_use]
pub(super) fn capability_filter_matches(
    entry: &CuratedModelEntryDto,
    filter: CapabilityFilter,
) -> bool {
    if filter == CapabilityFilter::All {
        return true;
    }
    let Some(caps) = entry.capabilities.as_ref() else {
        return false;
    };
    match filter {
        CapabilityFilter::All => true,
        CapabilityFilter::Vision => caps.supports_vision(),
        CapabilityFilter::Pdf => caps.supports_pdf(),
        CapabilityFilter::Audio => caps.supports_audio(),
        CapabilityFilter::Reasoning => caps.supports_reasoning(),
        CapabilityFilter::Decision => caps.request_kinds.contains(&RequestKind::Decision),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CapabilityBadgeTone {
    Info,
    Review,
    Done,
    Warn,
}

impl CapabilityBadgeTone {
    const fn pill_class(self) -> &'static str {
        match self {
            Self::Info => tw::GAUGE_PILL_INFO,
            Self::Review => tw::GAUGE_PILL_REVIEW,
            Self::Done => tw::GAUGE_PILL_DONE,
            Self::Warn => tw::GAUGE_PILL_WARN,
        }
    }
}

#[must_use]
pub(super) fn capability_badges(
    caps: &ModelCapabilitiesDto,
) -> Vec<(&'static str, CapabilityBadgeTone)> {
    let mut badges = Vec::new();
    if caps.request_kinds.contains(&RequestKind::Decision) {
        badges.push(("Decision", CapabilityBadgeTone::Warn));
    }
    if caps.supports_vision() {
        badges.push(("Vision", CapabilityBadgeTone::Info));
    }
    if caps.supports_pdf() {
        badges.push(("PDF", CapabilityBadgeTone::Info));
    }
    if caps.supports_audio() {
        badges.push(("Audio", CapabilityBadgeTone::Done));
    }
    if caps.supports_reasoning() {
        badges.push(("Reasoning", CapabilityBadgeTone::Review));
    }
    badges
}

#[must_use]
pub(super) fn format_context_hint(entry: &CuratedModelEntryDto) -> Option<String> {
    if let Some(ctx) = entry
        .context
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        return Some(ctx.to_owned());
    }
    entry
        .capabilities
        .as_ref()
        .and_then(|caps| caps.context_window)
        .map(format_context_window)
}

#[must_use]
pub(super) fn format_pricing_hint(entry: &CuratedModelEntryDto) -> Option<String> {
    entry.pricing.as_ref().and_then(format_pricing_per_million)
}

#[component]
pub(super) fn ModelCapabilityBadges(
    live_entry: Memo<Option<CuratedModelEntryDto>>,
) -> impl IntoView {
    let summary = Memo::new(move |_| {
        live_entry.with(|opt| {
            let item = opt.as_ref()?;
            let badges = item
                .capabilities
                .as_ref()
                .map(capability_badges)
                .unwrap_or_default();
            let context = format_context_hint(item);
            let pricing = format_pricing_hint(item);
            if badges.is_empty() && context.is_none() && pricing.is_none() {
                return None;
            }
            Some((badges, context, pricing))
        })
    });

    view! {
        {move || {
            let (badges, context, pricing) = summary.get()?;
            Some(view! {
                <div class="flex items-center gap-1 flex-wrap pt-0.5">
                    {badges
                        .into_iter()
                        .map(|(label, tone)| {
                            view! { <span class=tone.pill_class()>{label}</span> }
                        })
                        .collect_view()}
                    {context.map(|ctx| {
                        view! { <span class=tw::GAUGE_PILL title="Context window">{ctx}</span> }
                    })}
                    {pricing.map(|price| {
                        view! {
                            <span class=tw::GAUGE_PILL title="Price per 1M input / output tokens">
                                {price}
                            </span>
                        }
                    })}
                </div>
            })
        }}
    }
}

#[component]
pub(super) fn ModelCapabilityFilterBar(
    capability_filter: RwSignal<CapabilityFilter>,
) -> impl IntoView {
    view! {
        <div class="flex items-center gap-2 max-w-[740px]">
            <div class=format!("{HSCROLL_ROW} min-w-0 flex-1")>
                <div class=tw::SEG_WELL role="tablist" aria-label="Filter models by capability">
                    {CapabilityFilter::ALL
                        .iter()
                        .copied()
                        .map(|item| {
                            view! {
                                <button
                                    type="button"
                                    role="tab"
                                    class=tw::SEG_BTN
                                    aria-selected=move || {
                                        if capability_filter.get() == item {
                                            "true"
                                        } else {
                                            "false"
                                        }
                                    }
                                    on:click=move |_| capability_filter.set(item)
                                >
                                    {item.label()}
                                </button>
                            }
                        })
                        .collect_view()}
                </div>
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use beamshift_contracts::llm::{
        CapabilityFeature, Currency, Modality, MoneyAmount, RequestKind,
    };
    use beamshift_contracts::{
        CuratedModelEntryDto, HarnessId, ModelCapabilitiesDto, ModelEntrySourceWire,
        ModelPricingSummaryDto, ReasoningEffortLevel,
    };

    use super::{
        CapabilityFilter, capability_badges, capability_filter_matches, format_context_hint,
        format_pricing_hint,
    };

    fn entry_with_caps(
        id: &str,
        caps: ModelCapabilitiesDto,
        pricing: Option<ModelPricingSummaryDto>,
    ) -> Result<CuratedModelEntryDto, beamshift_contracts::InvalidHarnessId> {
        Ok(CuratedModelEntryDto {
            harness: HarnessId::parse("openrouter")?,
            id: id.to_owned(),
            name: id.to_owned(),
            discovered_name: Some(id.to_owned()),
            display_name_override: None,
            provider: Some(String::from("anthropic")),
            context: None,
            provider_override: None,
            context_override: None,
            default_effort: ReasoningEffortLevel::Medium,
            supported_efforts: vec![ReasoningEffortLevel::Medium],
            source: ModelEntrySourceWire::Discovered,
            enabled: true,
            enabled_override: None,
            has_override: false,
            undiscovered: false,
            capabilities: Some(caps),
            pricing,
            provider_instance_id: None,
        })
    }

    #[test]
    fn capability_filter_and_badges_match_modalities_and_pricing()
    -> Result<(), Box<dyn std::error::Error>> {
        let multimodal = entry_with_caps(
            "anthropic/claude-sonnet-4",
            ModelCapabilitiesDto {
                input_modalities: BTreeSet::from([
                    Modality::Text,
                    Modality::Image,
                    Modality::Document,
                ]),
                output_modalities: BTreeSet::from([Modality::Text]),
                request_kinds: BTreeSet::from([RequestKind::Chat]),
                features: BTreeSet::from([
                    CapabilityFeature::NativePdf,
                    CapabilityFeature::Reasoning,
                    CapabilityFeature::ToolCalls,
                ]),
                context_window: Some(200_000),
                ..ModelCapabilitiesDto::default()
            },
            Some(ModelPricingSummaryDto {
                currency: Currency::Usd,
                input_per_million: Some(MoneyAmount::from_decimal_str("3")?),
                output_per_million: Some(MoneyAmount::from_decimal_str("15")?),
                cached_input_per_million: None,
                per_request: None,
            }),
        )?;
        let decision = entry_with_caps(
            "typesafe/jev-1",
            ModelCapabilitiesDto {
                input_modalities: BTreeSet::from([Modality::Text]),
                output_modalities: BTreeSet::from([Modality::Text]),
                request_kinds: BTreeSet::from([RequestKind::Decision]),
                ..ModelCapabilitiesDto::default()
            },
            None,
        )?;

        assert!(capability_filter_matches(
            &multimodal,
            CapabilityFilter::All
        ));
        assert!(capability_filter_matches(
            &multimodal,
            CapabilityFilter::Vision
        ));
        assert!(capability_filter_matches(
            &multimodal,
            CapabilityFilter::Pdf
        ));
        assert!(capability_filter_matches(
            &multimodal,
            CapabilityFilter::Reasoning
        ));
        assert!(!capability_filter_matches(
            &multimodal,
            CapabilityFilter::Audio
        ));
        assert!(!capability_filter_matches(
            &multimodal,
            CapabilityFilter::Decision
        ));

        assert!(capability_filter_matches(
            &decision,
            CapabilityFilter::Decision
        ));
        assert!(!capability_filter_matches(
            &decision,
            CapabilityFilter::Vision
        ));

        assert_eq!(format_context_hint(&multimodal).as_deref(), Some("200K"));
        assert_eq!(
            format_pricing_hint(&multimodal).as_deref(),
            Some("$3 / $15")
        );

        let badges: Vec<&str> = capability_badges(multimodal.capabilities.as_ref().ok_or("caps")?)
            .into_iter()
            .map(|(label, _)| label)
            .collect();
        assert_eq!(badges, vec!["Vision", "PDF", "Reasoning"]);
        Ok(())
    }
}
