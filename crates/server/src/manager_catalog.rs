// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use beamshift_contracts::{
    HarnessId, ManagerCatalogResponse, ManagerModelDto, ReasoningEffortLevel,
};
use beamshift_core::ledger::{BlockPayload, NewBlock, ReasoningEffort};
use beamshift_core::manager_catalog::CatalogModel;

use crate::harness_policy::HarnessPolicy;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationConfig {
    pub harness: HarnessId,
    pub model: String,
    pub reasoning_effort: ReasoningEffort,
}

#[must_use]
pub fn filter_allowed_models(
    harnesses: &HarnessPolicy,
    models: Vec<CatalogModel>,
    allowed: &[HarnessId],
) -> Vec<CatalogModel> {
    let mut filtered: Vec<CatalogModel> = models
        .into_iter()
        .filter(|model| allowed.contains(&model.harness))
        .collect();
    filtered.sort_by_key(|model| harnesses.sort_index(&model.harness));
    filtered
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogSelectionError {
    CatalogUnavailable,
    UnknownHarness,
    UnknownModel,
    ModelHarnessMismatch,
    UnknownReasoningEffort,
    UnsupportedReasoningEffort,
}

impl CatalogSelectionError {
    #[must_use]
    pub const fn api_code(self) -> &'static str {
        match self {
            Self::CatalogUnavailable => "catalog_unavailable",
            Self::UnknownHarness => "unknown_harness",
            Self::UnknownModel => "unknown_model",
            Self::ModelHarnessMismatch => "model_harness_mismatch",
            Self::UnknownReasoningEffort => "unknown_reasoning_effort",
            Self::UnsupportedReasoningEffort => "unsupported_reasoning_effort",
        }
    }

    #[must_use]
    pub const fn user_message(self) -> &'static str {
        match self {
            Self::CatalogUnavailable => {
                "No manager models are available yet. Start a VM or refresh the model catalog."
            }
            Self::UnknownHarness => "Unknown manager harness.",
            Self::UnknownModel => "Unknown manager model.",
            Self::ModelHarnessMismatch => "Selected model does not belong to the selected harness.",
            Self::UnknownReasoningEffort => "Unknown reasoning effort level.",
            Self::UnsupportedReasoningEffort => {
                "Selected model does not support the requested reasoning effort."
            }
        }
    }
}

impl fmt::Display for CatalogSelectionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::CatalogUnavailable => "manager model catalog is unavailable",
            Self::UnknownHarness => "unknown manager harness",
            Self::UnknownModel => "unknown manager model",
            Self::ModelHarnessMismatch => "selected model does not belong to the selected harness",
            Self::UnknownReasoningEffort => "unknown reasoning effort level",
            Self::UnsupportedReasoningEffort => "selected reasoning effort is not supported",
        };
        formatter.write_str(message)
    }
}

impl Error for CatalogSelectionError {}

#[must_use]
pub const fn effort_to_wire(effort: ReasoningEffort) -> ReasoningEffortLevel {
    match effort {
        ReasoningEffort::None => ReasoningEffortLevel::None,
        ReasoningEffort::Minimal => ReasoningEffortLevel::Minimal,
        ReasoningEffort::Low => ReasoningEffortLevel::Low,
        ReasoningEffort::Medium => ReasoningEffortLevel::Medium,
        ReasoningEffort::High => ReasoningEffortLevel::High,
        ReasoningEffort::XHigh => ReasoningEffortLevel::XHigh,
        ReasoningEffort::Maximum => ReasoningEffortLevel::Maximum,
    }
}

pub const fn wire_to_effort(
    effort: ReasoningEffortLevel,
) -> Result<ReasoningEffort, CatalogSelectionError> {
    match effort {
        ReasoningEffortLevel::None => Ok(ReasoningEffort::None),
        ReasoningEffortLevel::Minimal => Ok(ReasoningEffort::Minimal),
        ReasoningEffortLevel::Low => Ok(ReasoningEffort::Low),
        ReasoningEffortLevel::Medium => Ok(ReasoningEffort::Medium),
        ReasoningEffortLevel::High => Ok(ReasoningEffort::High),
        ReasoningEffortLevel::XHigh => Ok(ReasoningEffort::XHigh),
        ReasoningEffortLevel::Maximum => Ok(ReasoningEffort::Maximum),
        ReasoningEffortLevel::Unknown => Err(CatalogSelectionError::UnknownReasoningEffort),
    }
}

#[must_use]
pub fn catalog_response(
    harnesses: &HarnessPolicy,
    allowed: &[HarnessId],
    models: &[CatalogModel],
    discovering_harnesses: Vec<HarnessId>,
) -> ManagerCatalogResponse {
    ManagerCatalogResponse {
        harnesses: harnesses.manager_harness_dtos(allowed),
        models: models
            .iter()
            .map(|model| ManagerModelDto {
                id: model.id.clone(),
                name: model.name.clone(),
                harness: model.harness.clone(),
                context: model.context.clone(),
                default_effort: effort_to_wire(model.default_effort),
                supported_efforts: model
                    .supported_efforts
                    .iter()
                    .copied()
                    .map(effort_to_wire)
                    .collect(),
            })
            .collect(),
        discovering_harnesses,
    }
}

pub fn validate_selection(
    harnesses: &HarnessPolicy,
    models: &[CatalogModel],
    harness: Option<&HarnessId>,
    model: Option<&str>,
    reasoning_effort: Option<ReasoningEffortLevel>,
) -> Result<(), CatalogSelectionError> {
    if harness.is_none() && model.is_none() && reasoning_effort.is_none() {
        return Ok(());
    }
    if let Some(harness_id) = harness
        && !harnesses.is_registered(harness_id)
    {
        return Err(CatalogSelectionError::UnknownHarness);
    }
    if models.is_empty() {
        return Err(CatalogSelectionError::CatalogUnavailable);
    }

    let selected_model = match model {
        Some(model_id) => Some(find_model(models, harness, model_id)?),
        None => None,
    };

    if let Some(raw_effort) = reasoning_effort {
        let effort = wire_to_effort(raw_effort)?;
        if let Some(spec) = selected_model
            && !spec.supported_efforts.contains(&effort)
        {
            return Err(CatalogSelectionError::UnsupportedReasoningEffort);
        }
    }

    Ok(())
}

pub fn resolve_config(
    harnesses: &HarnessPolicy,
    models: &[CatalogModel],
    existing: Option<&ConversationConfig>,
    harness: Option<&HarnessId>,
    model: Option<&str>,
    reasoning_effort: Option<ReasoningEffortLevel>,
) -> Result<ConversationConfig, CatalogSelectionError> {
    if models.is_empty() {
        return Err(CatalogSelectionError::CatalogUnavailable);
    }
    validate_selection(harnesses, models, harness, model, reasoning_effort)?;
    let spec = match (model, harness) {
        (Some(model_id), req_harness) => find_model(models, req_harness, model_id)?,
        (None, Some(harness_id)) => existing
            .and_then(|current| find_model(models, Some(&current.harness), &current.model).ok())
            .filter(|current| current.harness == *harness_id)
            .or_else(|| default_model_for_harness(models, harness_id))
            .ok_or(CatalogSelectionError::CatalogUnavailable)?,
        (None, None) => match existing {
            Some(current) => find_model(models, Some(&current.harness), &current.model)
                .map_err(|_| CatalogSelectionError::UnknownModel)?,
            None => models
                .first()
                .ok_or(CatalogSelectionError::CatalogUnavailable)?,
        },
    };
    let effort = match reasoning_effort {
        Some(requested) => wire_to_effort(requested)?,
        None => existing
            .map(|current| current.reasoning_effort)
            .filter(|current| spec.supported_efforts.contains(current))
            .unwrap_or(spec.default_effort),
    };
    if !spec.supported_efforts.contains(&effort) {
        return Err(CatalogSelectionError::UnsupportedReasoningEffort);
    }
    Ok(ConversationConfig {
        harness: spec.harness.clone(),
        model: spec.id.clone(),
        reasoning_effort: effort,
    })
}

#[must_use]
pub fn config_block(config: ConversationConfig) -> NewBlock {
    NewBlock::hidden(BlockPayload::ConversationConfig {
        harness: config.harness.as_str().to_owned(),
        model: config.model,
        reasoning_effort: config.reasoning_effort,
    })
}

pub(crate) fn find_model<'a>(
    models: &'a [CatalogModel],
    harness: Option<&HarnessId>,
    id: &str,
) -> Result<&'a CatalogModel, CatalogSelectionError> {
    match harness {
        Some(harness_id) => {
            if let Some(found) = models
                .iter()
                .find(|spec| spec.harness == *harness_id && spec.id == id)
            {
                return Ok(found);
            }
            if models.iter().any(|spec| spec.id == id) {
                Err(CatalogSelectionError::ModelHarnessMismatch)
            } else {
                Err(CatalogSelectionError::UnknownModel)
            }
        }
        None => models
            .iter()
            .find(|spec| spec.id == id)
            .ok_or(CatalogSelectionError::UnknownModel),
    }
}

fn default_model_for_harness<'a>(
    models: &'a [CatalogModel],
    harness_id: &HarnessId,
) -> Option<&'a CatalogModel> {
    models.iter().find(|spec| spec.harness == *harness_id)
}
