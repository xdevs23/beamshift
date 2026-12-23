// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    CuratedModelEntryDto, HarnessId, ReasoningEffortLevel, UpsertCustomModelRequest,
    normalize_custom_model_slug,
};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) enum HarnessFilter {
    #[default]
    All,
    Harness(HarnessId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CustomModelFormMode {
    Create,
    Edit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CustomModelFormError {
    MissingHarness,
    InvalidSlug,
    NoEffortsSelected,
    DefaultEffortNotSupported,
}

impl CustomModelFormError {
    #[must_use]
    pub(super) const fn message(self) -> &'static str {
        match self {
            Self::MissingHarness => "Select a harness.",
            Self::InvalidSlug => {
                "Enter a valid model slug without spaces, control characters, or a leading dash."
            }
            Self::NoEffortsSelected => "Select at least one reasoning effort level.",
            Self::DefaultEffortNotSupported => {
                "Default reasoning effort must be one of the selected effort levels."
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CustomModelFormDraft {
    pub(super) mode: CustomModelFormMode,
    pub(super) harness: Option<HarnessId>,
    pub(super) model_id: String,
    pub(super) enabled: bool,
    pub(super) display_name: String,
    pub(super) provider: String,
    pub(super) context: String,
    pub(super) supported_efforts: Vec<ReasoningEffortLevel>,
    pub(super) default_effort: ReasoningEffortLevel,
}

impl CustomModelFormDraft {
    #[must_use]
    pub(super) fn new_create(default_harness: Option<HarnessId>) -> Self {
        Self {
            mode: CustomModelFormMode::Create,
            harness: default_harness,
            model_id: String::new(),
            enabled: true,
            display_name: String::new(),
            provider: String::new(),
            context: String::new(),
            supported_efforts: vec![
                ReasoningEffortLevel::Low,
                ReasoningEffortLevel::Medium,
                ReasoningEffortLevel::High,
            ],
            default_effort: ReasoningEffortLevel::Medium,
        }
    }

    #[must_use]
    pub(super) fn from_entry(entry: &CuratedModelEntryDto) -> Self {
        let supported_efforts: Vec<ReasoningEffortLevel> = entry
            .supported_efforts
            .iter()
            .copied()
            .filter(|effort| *effort != ReasoningEffortLevel::Unknown)
            .collect();
        let default_effort = if supported_efforts.contains(&entry.default_effort) {
            entry.default_effort
        } else {
            supported_efforts
                .first()
                .copied()
                .unwrap_or(ReasoningEffortLevel::Medium)
        };
        Self {
            mode: CustomModelFormMode::Edit,
            harness: Some(entry.harness.clone()),
            model_id: entry.id.clone(),
            enabled: entry.enabled,
            display_name: entry.display_name_override.clone().unwrap_or_default(),
            provider: entry.provider.clone().unwrap_or_default(),
            context: entry.context.clone().unwrap_or_default(),
            supported_efforts,
            default_effort,
        }
    }

    pub(super) fn toggle_effort(&mut self, effort: ReasoningEffortLevel) {
        if effort == ReasoningEffortLevel::Unknown {
            return;
        }
        if self.supported_efforts.contains(&effort) {
            self.supported_efforts.retain(|item| *item != effort);
            if self.default_effort == effort
                && let Some(&first) = self.supported_efforts.first()
            {
                self.default_effort = first;
            }
        } else {
            self.supported_efforts.push(effort);
            self.supported_efforts.sort_by_key(|item| item.rank());
            if !self.supported_efforts.contains(&self.default_effort) {
                self.default_effort = effort;
            }
        }
    }

    pub(super) fn set_default_effort(&mut self, effort: ReasoningEffortLevel) {
        if self.supported_efforts.contains(&effort) {
            self.default_effort = effort;
        }
    }

    pub(super) fn build_request(&self) -> Result<UpsertCustomModelRequest, CustomModelFormError> {
        let Some(harness) = self.harness.clone() else {
            return Err(CustomModelFormError::MissingHarness);
        };
        let Some(slug) = normalize_custom_model_slug(&self.model_id) else {
            return Err(CustomModelFormError::InvalidSlug);
        };
        let mut efforts = Vec::with_capacity(self.supported_efforts.len());
        for &effort in &self.supported_efforts {
            if effort != ReasoningEffortLevel::Unknown && !efforts.contains(&effort) {
                efforts.push(effort);
            }
        }
        if efforts.is_empty() {
            return Err(CustomModelFormError::NoEffortsSelected);
        }
        if !efforts.contains(&self.default_effort) {
            return Err(CustomModelFormError::DefaultEffortNotSupported);
        }
        Ok(UpsertCustomModelRequest {
            harness,
            model_id: slug.to_owned(),
            enabled: self.enabled,
            display_name: trim_optional(&self.display_name),
            provider: trim_optional(&self.provider),
            context: trim_optional(&self.context),
            default_effort: self.default_effort,
            supported_efforts: efforts,
        })
    }
}

fn trim_optional(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[must_use]
pub(super) fn filter_models(
    models: &[CuratedModelEntryDto],
    harness_filter: &HarnessFilter,
    query: &str,
) -> Vec<CuratedModelEntryDto> {
    let q = query.trim().to_lowercase();
    models
        .iter()
        .filter(|model| match harness_filter {
            HarnessFilter::All => true,
            HarnessFilter::Harness(id) => model.harness == *id,
        })
        .filter(|model| {
            if q.is_empty() {
                return true;
            }
            model.name.to_lowercase().contains(&q)
                || model.id.to_lowercase().contains(&q)
                || model.harness.as_str().to_lowercase().contains(&q)
                || model
                    .discovered_name
                    .as_deref()
                    .is_some_and(|name| name.to_lowercase().contains(&q))
                || model
                    .provider
                    .as_deref()
                    .is_some_and(|provider| provider.to_lowercase().contains(&q))
                || model
                    .context
                    .as_deref()
                    .is_some_and(|context| context.to_lowercase().contains(&q))
        })
        .cloned()
        .collect()
}

#[must_use]
pub(super) fn count_enabled_models(models: &[CuratedModelEntryDto]) -> usize {
    models.iter().filter(|model| model.enabled).count()
}

#[must_use]
pub(super) const fn effort_label(effort: ReasoningEffortLevel) -> &'static str {
    match effort {
        ReasoningEffortLevel::None => "None",
        ReasoningEffortLevel::Minimal => "Minimal",
        ReasoningEffortLevel::Low => "Low",
        ReasoningEffortLevel::Medium => "Medium",
        ReasoningEffortLevel::High => "High",
        ReasoningEffortLevel::XHigh => "XHigh",
        ReasoningEffortLevel::Maximum => "Max",
        ReasoningEffortLevel::Unknown => "Unknown",
    }
}
