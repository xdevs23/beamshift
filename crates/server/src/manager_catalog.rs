// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    ManagerCatalogResponse, ManagerHarnessDto, ManagerHarnessId, ManagerModelDto,
    ReasoningEffortLevel,
};
use beamshift_core::ledger::{BlockPayload, NewBlock, ReasoningEffort};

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

struct ModelSpec {
    id: &'static str,
    name: &'static str,
    harness: ManagerHarnessId,
    context: Option<&'static str>,
    default_effort: ReasoningEffort,
    supported_efforts: &'static [ReasoningEffort],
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

const MODELS: &[ModelSpec] = &[
    ModelSpec {
        id: "claude-opus-5.5",
        name: "Claude Opus 5.5",
        harness: ManagerHarnessId::Cc,
        context: None,
        default_effort: ReasoningEffort::High,
        supported_efforts: ReasoningEffort::ALL,
    },
    ModelSpec {
        id: "claude-sonnet-5.5",
        name: "Claude Sonnet 5.5",
        harness: ManagerHarnessId::Cc,
        context: None,
        default_effort: ReasoningEffort::Medium,
        supported_efforts: ReasoningEffort::ALL,
    },
    ModelSpec {
        id: "gemini-4-neon",
        name: "Gemini 4 Neon",
        harness: ManagerHarnessId::Agy,
        context: None,
        default_effort: ReasoningEffort::High,
        supported_efforts: ReasoningEffort::ALL,
    },
    ModelSpec {
        id: "claude-opus-5.5-ext",
        name: "Claude Opus 5.5 (Extended Context)",
        harness: ManagerHarnessId::Cc,
        context: None,
        default_effort: ReasoningEffort::Maximum,
        supported_efforts: ReasoningEffort::ALL,
    },
    ModelSpec {
        id: "claude-haiku-5.5",
        name: "Claude Haiku 5.5",
        harness: ManagerHarnessId::Cc,
        context: None,
        default_effort: ReasoningEffort::Low,
        supported_efforts: ReasoningEffort::ALL,
    },
    ModelSpec {
        id: "gemini-4-carbon",
        name: "Gemini 4 Carbon",
        harness: ManagerHarnessId::Agy,
        context: None,
        default_effort: ReasoningEffort::Medium,
        supported_efforts: ReasoningEffort::ALL,
    },
    ModelSpec {
        id: "gemini-4-hydrogen",
        name: "Gemini 4 Hydrogen",
        harness: ManagerHarnessId::Agy,
        context: None,
        default_effort: ReasoningEffort::Low,
        supported_efforts: ReasoningEffort::ALL,
    },
    ModelSpec {
        id: "gpt-5.4-codex",
        name: "GPT-5.4 Codex",
        harness: ManagerHarnessId::Pi,
        context: Some("200K"),
        default_effort: ReasoningEffort::High,
        supported_efforts: ReasoningEffort::ALL,
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogSelectionError {
    UnknownHarness,
    UnknownModel,
    ModelHarnessMismatch,
    UnknownReasoningEffort,
    UnsupportedReasoningEffort,
}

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
pub fn harness_from_stored(raw: &str) -> ManagerHarnessId {
    match raw {
        "cc" => ManagerHarnessId::Cc,
        "agy" => ManagerHarnessId::Agy,
        "pi" => ManagerHarnessId::Pi,
        _ => ManagerHarnessId::Unknown,
    }
}

const fn harness_to_stored(id: ManagerHarnessId) -> Result<&'static str, CatalogSelectionError> {
    match id {
        ManagerHarnessId::Cc => Ok("cc"),
        ManagerHarnessId::Agy => Ok("agy"),
        ManagerHarnessId::Pi => Ok("pi"),
        ManagerHarnessId::Unknown => Err(CatalogSelectionError::UnknownHarness),
    }
}

#[must_use]
pub fn catalog_response() -> ManagerCatalogResponse {
    ManagerCatalogResponse {
        harnesses: HARNESSES
            .iter()
            .map(|harness| ManagerHarnessDto {
                id: harness.id,
                label: harness.label.to_owned(),
                short: harness.short.to_owned(),
            })
            .collect(),
        models: MODELS
            .iter()
            .map(|model| ManagerModelDto {
                id: model.id.to_owned(),
                name: model.name.to_owned(),
                harness: model.harness,
                context: model.context.map(str::to_owned),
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
    harness: Option<ManagerHarnessId>,
    model: Option<&str>,
    reasoning_effort: Option<ReasoningEffortLevel>,
) -> Result<(), CatalogSelectionError> {
    if let Some(harness_id) = harness
        && !HARNESSES.iter().any(|spec| spec.id == harness_id)
    {
        return Err(CatalogSelectionError::UnknownHarness);
    }

    let selected_model = match model {
        Some(model_id) => {
            let spec = find_model(model_id).ok_or(CatalogSelectionError::UnknownModel)?;
            if let Some(harness_id) = harness
                && spec.harness != harness_id
            {
                return Err(CatalogSelectionError::ModelHarnessMismatch);
            }
            Some(spec)
        }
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
    existing: Option<&ConversationConfig>,
    harness: Option<ManagerHarnessId>,
    model: Option<&str>,
    reasoning_effort: Option<ReasoningEffortLevel>,
) -> Result<ConversationConfig, CatalogSelectionError> {
    validate_selection(harness, model, reasoning_effort)?;
    let spec = match (model, harness) {
        (Some(model_id), _) => find_model(model_id).ok_or(CatalogSelectionError::UnknownModel)?,
        (None, Some(harness_id)) => existing
            .and_then(|current| find_model(&current.model))
            .filter(|current| current.harness == harness_id)
            .or_else(|| default_model_for_harness(harness_id))
            .ok_or(CatalogSelectionError::UnknownHarness)?,
        (None, None) => existing
            .and_then(|current| find_model(&current.model))
            .or_else(|| MODELS.first())
            .ok_or(CatalogSelectionError::UnknownModel)?,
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
        harness: spec.harness,
        model: spec.id.to_owned(),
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

fn find_model(id: &str) -> Option<&'static ModelSpec> {
    MODELS.iter().find(|spec| spec.id == id)
}

fn default_model_for_harness(harness_id: ManagerHarnessId) -> Option<&'static ModelSpec> {
    MODELS.iter().find(|spec| spec.harness == harness_id)
}
