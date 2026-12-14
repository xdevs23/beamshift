// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use beamshift_contracts::{
    ManagerCatalogResponse, ManagerHarnessDto, ManagerHarnessId, ManagerModelDto,
    ReasoningEffortLevel,
};
use beamshift_core::ledger::{BlockPayload, NewBlock, ReasoningEffort};
use beamshift_core::manager_catalog::{CatalogHarness, CatalogModel};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationConfig {
    pub harness: ManagerHarnessId,
    pub model: String,
    pub reasoning_effort: ReasoningEffort,
}

struct HarnessSpec {
    id: ManagerHarnessId,
    label: &'static str,
    short: &'static str,
}

const HARNESSES: &[HarnessSpec] = &[
    HarnessSpec {
        id: ManagerHarnessId::Cc,
        label: "Claude Code",
        short: "CC",
    },
    HarnessSpec {
        id: ManagerHarnessId::Agy,
        label: "Antigravity",
        short: "AGY",
    },
    HarnessSpec {
        id: ManagerHarnessId::Pi,
        label: "Pi",
        short: "PI",
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogSelectionError {
    CatalogUnavailable,
    UnknownHarness,
    UnknownModel,
    ModelHarnessMismatch,
    UnknownReasoningEffort,
    UnsupportedReasoningEffort,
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
pub const fn catalog_to_harness(harness: CatalogHarness) -> ManagerHarnessId {
    match harness {
        CatalogHarness::Cc => ManagerHarnessId::Cc,
        CatalogHarness::Agy => ManagerHarnessId::Agy,
        CatalogHarness::Pi => ManagerHarnessId::Pi,
    }
}

pub const fn harness_to_catalog(
    id: ManagerHarnessId,
) -> Result<CatalogHarness, CatalogSelectionError> {
    match id {
        ManagerHarnessId::Cc => Ok(CatalogHarness::Cc),
        ManagerHarnessId::Agy => Ok(CatalogHarness::Agy),
        ManagerHarnessId::Pi => Ok(CatalogHarness::Pi),
        ManagerHarnessId::Unknown => Err(CatalogSelectionError::UnknownHarness),
    }
}

#[must_use]
pub fn harness_from_stored(raw: &str) -> ManagerHarnessId {
    raw.parse::<CatalogHarness>()
        .map_or(ManagerHarnessId::Unknown, catalog_to_harness)
}

pub const fn harness_to_stored(
    id: ManagerHarnessId,
) -> Result<&'static str, CatalogSelectionError> {
    match harness_to_catalog(id) {
        Ok(harness) => Ok(harness.as_str()),
        Err(err) => Err(err),
    }
}

#[must_use]
pub fn catalog_response(models: &[CatalogModel]) -> ManagerCatalogResponse {
    ManagerCatalogResponse {
        harnesses: HARNESSES
            .iter()
            .map(|harness| ManagerHarnessDto {
                id: harness.id,
                label: harness.label.to_owned(),
                short: harness.short.to_owned(),
            })
            .collect(),
        models: models
            .iter()
            .map(|model| ManagerModelDto {
                id: model.id.clone(),
                name: model.name.clone(),
                harness: catalog_to_harness(model.harness),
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
    }
}

pub fn validate_selection(
    models: &[CatalogModel],
    harness: Option<ManagerHarnessId>,
    model: Option<&str>,
    reasoning_effort: Option<ReasoningEffortLevel>,
) -> Result<(), CatalogSelectionError> {
    if harness.is_none() && model.is_none() && reasoning_effort.is_none() {
        return Ok(());
    }
    if let Some(harness_id) = harness
        && !HARNESSES.iter().any(|spec| spec.id == harness_id)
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
    models: &[CatalogModel],
    existing: Option<&ConversationConfig>,
    harness: Option<ManagerHarnessId>,
    model: Option<&str>,
    reasoning_effort: Option<ReasoningEffortLevel>,
) -> Result<ConversationConfig, CatalogSelectionError> {
    if models.is_empty() {
        return Err(CatalogSelectionError::CatalogUnavailable);
    }
    validate_selection(models, harness, model, reasoning_effort)?;
    let spec = match (model, harness) {
        (Some(model_id), req_harness) => find_model(models, req_harness, model_id)?,
        (None, Some(harness_id)) => existing
            .and_then(|current| find_model(models, Some(current.harness), &current.model).ok())
            .filter(|current| catalog_to_harness(current.harness) == harness_id)
            .or_else(|| default_model_for_harness(models, harness_id))
            .ok_or(CatalogSelectionError::CatalogUnavailable)?,
        (None, None) => match existing {
            Some(current) => find_model(models, Some(current.harness), &current.model)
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
        harness: catalog_to_harness(spec.harness),
        model: spec.id.clone(),
        reasoning_effort: effort,
    })
}

pub fn config_block(config: ConversationConfig) -> Result<NewBlock, CatalogSelectionError> {
    let harness = harness_to_stored(config.harness)?;
    Ok(NewBlock::hidden(BlockPayload::ConversationConfig {
        harness: harness.to_owned(),
        model: config.model,
        reasoning_effort: config.reasoning_effort,
    }))
}

fn find_model<'a>(
    models: &'a [CatalogModel],
    harness: Option<ManagerHarnessId>,
    id: &str,
) -> Result<&'a CatalogModel, CatalogSelectionError> {
    match harness {
        Some(harness_id) => {
            let expected = harness_to_catalog(harness_id)?;
            if let Some(found) = models
                .iter()
                .find(|spec| spec.harness == expected && spec.id == id)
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

fn default_model_for_harness(
    models: &[CatalogModel],
    harness_id: ManagerHarnessId,
) -> Option<&CatalogModel> {
    let expected = harness_to_catalog(harness_id).ok()?;
    models.iter().find(|spec| spec.harness == expected)
}
