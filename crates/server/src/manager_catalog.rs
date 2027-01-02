// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use beamshift_contracts::{
    CUSTOM_MODEL_DEFAULT_EFFORT, CUSTOM_MODEL_FALLBACK_EFFORTS, DisabledCatalogModelDto, HarnessId,
    ManagerCatalogResponse, ManagerModelDto, ReasoningEffortLevel, normalize_custom_model_slug,
};
use beamshift_core::ledger::{BlockPayload, NewBlock, ReasoningEffort};
use beamshift_core::manager_catalog::{CatalogCommand, CatalogModel, ManagerCatalogStore};
use beamshift_core::model_curation::{
    ModelCurationConfig, ModelCurationStore, apply_model_curation, apply_model_display_metadata,
};
use beamshift_store::{SqliteStore, StoreError};

use crate::catalog_capabilities::CatalogMetadataLookup;
use crate::harness_policy::HarnessPolicy;
use crate::manager_vm::CatalogDiscoverySnapshot;

#[derive(Debug, Clone)]
pub struct CatalogCurationData {
    pub discovered: Vec<CatalogModel>,
    pub effective: Vec<CatalogModel>,
    pub curation: ModelCurationConfig,
}

pub fn load_catalog_curation_data(store: &SqliteStore) -> Result<CatalogCurationData, StoreError> {
    let discovered = store.list_catalog_models()?;
    let curation = store.get_model_curation_config()?;
    let effective = apply_model_curation(&discovered, &curation);
    Ok(CatalogCurationData {
        discovered,
        effective,
        curation,
    })
}

pub fn load_display_catalog_models(store: &SqliteStore) -> Result<Vec<CatalogModel>, StoreError> {
    let discovered = store.list_catalog_models()?;
    let curation = store.get_model_curation_config()?;
    Ok(apply_model_display_metadata(&discovered, &curation))
}

#[derive(Clone, Copy)]
pub struct CatalogSelectionContext<'a> {
    pub harnesses: &'a HarnessPolicy,
    pub allowed: &'a [HarnessId],
    pub models: &'a [CatalogModel],
    pub uncurated_models: &'a [CatalogModel],
    pub curation: &'a ModelCurationConfig,
    pub metadata: Option<&'a CatalogMetadataLookup>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationConfig {
    pub harness: HarnessId,
    pub model: String,
    pub reasoning_effort: ReasoningEffort,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedEffortOrigin {
    Explicit,
    Inherited,
    ModelDefault,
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
    AllowlistEmpty,
    UnknownHarness,
    UnknownModel,
    InvalidModel,
    ModelNotAllowed,
    IncompatibleModel,
    UnknownReasoningEffort,
    UnsupportedReasoningEffort,
}

impl CatalogSelectionError {
    #[must_use]
    pub const fn api_code(self) -> &'static str {
        match self {
            Self::CatalogUnavailable => "catalog_unavailable",
            Self::AllowlistEmpty => "allowlist_empty",
            Self::UnknownHarness => "unknown_harness",
            Self::UnknownModel => "unknown_model",
            Self::InvalidModel => "invalid_model",
            Self::ModelNotAllowed => "model_not_allowed",
            Self::IncompatibleModel => "incompatible_model_capabilities",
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
            Self::AllowlistEmpty => {
                "All models are hidden by the Models allowlist policy. Enable at least one model in Settings > Models."
            }
            Self::UnknownHarness => "Unknown manager harness.",
            Self::UnknownModel => "Unknown manager model.",
            Self::InvalidModel => "Invalid manager model identifier.",
            Self::ModelNotAllowed => {
                "Selected model is disabled or not allowed by global model settings."
            }
            Self::IncompatibleModel => "Selected model does not support chat conversations.",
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
            Self::AllowlistEmpty => "all models are hidden by the Models allowlist policy",
            Self::UnknownHarness => "unknown manager harness",
            Self::UnknownModel => "unknown manager model",
            Self::InvalidModel => "invalid manager model identifier",
            Self::ModelNotAllowed => {
                "selected manager model is not allowed by global model settings"
            }
            Self::IncompatibleModel => "selected manager model does not support chat conversations",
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
    curation: &ModelCurationConfig,
    commands: &[CatalogCommand],
    discovery: CatalogDiscoverySnapshot,
) -> ManagerCatalogResponse {
    let disabled_models = curation
        .entries
        .iter()
        .filter(|entry| entry.enabled == Some(false) && allowed.contains(&entry.harness))
        .map(|entry| DisabledCatalogModelDto {
            harness: entry.harness.clone(),
            id: entry.model_id.clone(),
        })
        .collect();
    ManagerCatalogResponse {
        harnesses: harnesses.manager_harness_dtos(allowed, commands),
        models: models
            .iter()
            .map(|model| ManagerModelDto {
                id: model.id.clone(),
                name: model.name.clone(),
                harness: model.harness.clone(),
                provider: model.provider.clone(),
                context: model.context.clone(),
                default_effort: effort_to_wire(model.default_effort),
                supported_efforts: model
                    .supported_efforts
                    .iter()
                    .copied()
                    .map(effort_to_wire)
                    .collect(),
                capabilities: None,
                pricing: None,
                provider_instance_id: None,
            })
            .collect(),
        discovering_harnesses: discovery.discovering_harnesses,
        discovery_statuses: discovery.discovery_statuses,
        enforce_allowlist: curation.enforce_allowlist,
        disabled_models,
    }
}

const CUSTOM_MODEL_DEFAULT_EFFORT_CORE: ReasoningEffort =
    match wire_to_effort(CUSTOM_MODEL_DEFAULT_EFFORT) {
        Ok(effort) => effort,
        Err(_) => ReasoningEffort::Medium,
    };

struct ResolvedModelSpec {
    harness: HarnessId,
    id: String,
    default_effort: ReasoningEffort,
    supported_efforts: Vec<ReasoningEffort>,
}

impl ResolvedModelSpec {
    fn from_catalog(model: &CatalogModel) -> Self {
        Self {
            harness: model.harness.clone(),
            id: model.id.clone(),
            default_effort: model.default_effort,
            supported_efforts: model.supported_efforts.clone(),
        }
    }
}

fn custom_model_spec(
    models: &[CatalogModel],
    harness_id: &HarnessId,
    slug: &str,
) -> ResolvedModelSpec {
    let mut supported_efforts: Vec<ReasoningEffort> = ReasoningEffort::ALL
        .iter()
        .copied()
        .filter(|effort| {
            models
                .iter()
                .any(|spec| spec.harness == *harness_id && spec.supported_efforts.contains(effort))
        })
        .collect();
    if supported_efforts.is_empty() {
        supported_efforts = CUSTOM_MODEL_FALLBACK_EFFORTS
            .iter()
            .copied()
            .filter_map(|effort| wire_to_effort(effort).ok())
            .collect();
    }
    let default_effort = models
        .iter()
        .filter(|spec| spec.harness == *harness_id)
        .map(|spec| spec.default_effort)
        .find(|effort| supported_efforts.contains(effort))
        .unwrap_or_else(|| {
            if supported_efforts.contains(&CUSTOM_MODEL_DEFAULT_EFFORT_CORE) {
                CUSTOM_MODEL_DEFAULT_EFFORT_CORE
            } else {
                supported_efforts
                    .first()
                    .copied()
                    .unwrap_or(CUSTOM_MODEL_DEFAULT_EFFORT_CORE)
            }
        });
    ResolvedModelSpec {
        harness: harness_id.clone(),
        id: slug.to_owned(),
        default_effort,
        supported_efforts,
    }
}

fn empty_catalog_error(
    ctx: &CatalogSelectionContext<'_>,
    harness: Option<&HarnessId>,
) -> CatalogSelectionError {
    if ctx.curation.enforce_allowlist {
        return CatalogSelectionError::AllowlistEmpty;
    }
    let had_discovered = harness.map_or(!ctx.uncurated_models.is_empty(), |harness_id| {
        ctx.uncurated_models
            .iter()
            .any(|model| model.harness == *harness_id)
    });
    if had_discovered {
        CatalogSelectionError::ModelNotAllowed
    } else {
        CatalogSelectionError::CatalogUnavailable
    }
}

fn resolve_model_spec(
    ctx: &CatalogSelectionContext<'_>,
    harness: Option<&HarnessId>,
    raw_model: &str,
) -> Result<ResolvedModelSpec, CatalogSelectionError> {
    if let Some(harness_id) = harness {
        let slug =
            normalize_custom_model_slug(raw_model).ok_or(CatalogSelectionError::InvalidModel)?;
        if let Some(found) = ctx
            .models
            .iter()
            .find(|spec| spec.harness == *harness_id && spec.id == slug)
        {
            if !ctx.is_chat_compatible(harness_id, &found.id, &found.supported_efforts) {
                return Err(CatalogSelectionError::IncompatibleModel);
            }
            return Ok(ResolvedModelSpec::from_catalog(found));
        }
        if ctx.curation.is_explicitly_disabled(harness_id, slug) {
            return Err(CatalogSelectionError::ModelNotAllowed);
        }
        if ctx.curation.enforce_allowlist && !ctx.curation.is_explicitly_enabled(harness_id, slug) {
            return Err(CatalogSelectionError::ModelNotAllowed);
        }
        if !ctx.is_chat_compatible(harness_id, slug, &[]) {
            return Err(CatalogSelectionError::IncompatibleModel);
        }
        let effort_source = if ctx
            .uncurated_models
            .iter()
            .any(|spec| spec.harness == *harness_id)
        {
            ctx.uncurated_models
        } else {
            ctx.models
        };
        Ok(custom_model_spec(effort_source, harness_id, slug))
    } else {
        if ctx.models.is_empty() {
            if let Some(slug) = normalize_custom_model_slug(raw_model)
                && (ctx.curation.enforce_allowlist
                    || ctx.curation.has_explicitly_disabled_model_id(slug))
            {
                return Err(CatalogSelectionError::ModelNotAllowed);
            }
            return Err(empty_catalog_error(ctx, None));
        }
        let slug =
            normalize_custom_model_slug(raw_model).ok_or(CatalogSelectionError::UnknownModel)?;
        match find_model(ctx.models, None, slug) {
            Ok(found) => {
                if !ctx.is_chat_compatible(&found.harness, &found.id, &found.supported_efforts) {
                    return Err(CatalogSelectionError::IncompatibleModel);
                }
                Ok(ResolvedModelSpec::from_catalog(found))
            }
            Err(_) => {
                if ctx.curation.enforce_allowlist
                    || ctx.curation.has_explicitly_disabled_model_id(slug)
                {
                    Err(CatalogSelectionError::ModelNotAllowed)
                } else {
                    Err(CatalogSelectionError::UnknownModel)
                }
            }
        }
    }
}

impl CatalogSelectionContext<'_> {
    fn is_known_harness(&self, harness_id: &HarnessId) -> bool {
        self.harnesses.is_registered(harness_id) || self.allowed.contains(harness_id)
    }

    fn is_chat_compatible(
        &self,
        harness: &HarnessId,
        model_id: &str,
        efforts: &[ReasoningEffort],
    ) -> bool {
        self.metadata.is_none_or(|meta| {
            meta.satisfies_chat_needs(self.harnesses, harness, model_id, efforts)
        })
    }
}

fn resolve_existing_spec(
    ctx: &CatalogSelectionContext<'_>,
    current: &ConversationConfig,
) -> Result<ResolvedModelSpec, CatalogSelectionError> {
    if !ctx.is_known_harness(&current.harness) {
        return Err(CatalogSelectionError::UnknownHarness);
    }
    resolve_model_spec(ctx, Some(&current.harness), &current.model)
}

pub fn validate_selection(
    ctx: &CatalogSelectionContext<'_>,
    harness: Option<&HarnessId>,
    model: Option<&str>,
    reasoning_effort: Option<ReasoningEffortLevel>,
) -> Result<(), CatalogSelectionError> {
    if harness.is_none() && model.is_none() && reasoning_effort.is_none() {
        return Ok(());
    }
    if harness.is_some_and(|harness_id| !ctx.is_known_harness(harness_id)) {
        return Err(CatalogSelectionError::UnknownHarness);
    }

    let selected_model = match model {
        Some(model_id) => Some(resolve_model_spec(ctx, harness, model_id)?),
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

pub fn validate_existing_config(
    ctx: &CatalogSelectionContext<'_>,
    existing: &ConversationConfig,
) -> Result<ConversationConfig, CatalogSelectionError> {
    resolve_config(ctx, Some(existing), None, None, None)
}

pub fn resolve_config(
    ctx: &CatalogSelectionContext<'_>,
    existing: Option<&ConversationConfig>,
    harness: Option<&HarnessId>,
    model: Option<&str>,
    reasoning_effort: Option<ReasoningEffortLevel>,
) -> Result<ConversationConfig, CatalogSelectionError> {
    resolve_config_with_effort_source(ctx, existing, harness, model, reasoning_effort)
        .map(|(config, _)| config)
}

pub fn resolve_config_with_effort_source(
    ctx: &CatalogSelectionContext<'_>,
    existing: Option<&ConversationConfig>,
    harness: Option<&HarnessId>,
    model: Option<&str>,
    reasoning_effort: Option<ReasoningEffortLevel>,
) -> Result<(ConversationConfig, ResolvedEffortOrigin), CatalogSelectionError> {
    validate_selection(ctx, harness, model, reasoning_effort)?;
    let spec = match (model, harness) {
        (Some(model_id), req_harness) => resolve_model_spec(ctx, req_harness, model_id)?,
        (None, Some(harness_id)) => existing
            .filter(|current| current.harness == *harness_id)
            .and_then(|current| resolve_model_spec(ctx, Some(harness_id), &current.model).ok())
            .or_else(|| {
                default_model_for_harness(ctx, harness_id).map(ResolvedModelSpec::from_catalog)
            })
            .ok_or_else(|| empty_catalog_error(ctx, Some(harness_id)))?,
        (None, None) => match existing {
            Some(current) => resolve_existing_spec(ctx, current)?,
            None => ctx
                .models
                .iter()
                .find(|spec| {
                    ctx.is_chat_compatible(&spec.harness, &spec.id, &spec.supported_efforts)
                })
                .map(ResolvedModelSpec::from_catalog)
                .ok_or_else(|| empty_catalog_error(ctx, None))?,
        },
    };
    let (effort, effort_origin) = match reasoning_effort {
        Some(requested) => (wire_to_effort(requested)?, ResolvedEffortOrigin::Explicit),
        None => match existing
            .map(|current| current.reasoning_effort)
            .filter(|current| spec.supported_efforts.contains(current))
        {
            Some(inherited) => (inherited, ResolvedEffortOrigin::Inherited),
            None => (spec.default_effort, ResolvedEffortOrigin::ModelDefault),
        },
    };
    if !spec.supported_efforts.contains(&effort) {
        return Err(CatalogSelectionError::UnsupportedReasoningEffort);
    }
    Ok((
        ConversationConfig {
            harness: spec.harness,
            model: spec.id,
            reasoning_effort: effort,
        },
        effort_origin,
    ))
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
    models
        .iter()
        .find(|spec| harness.is_none_or(|h| spec.harness == *h) && spec.id == id)
        .ok_or(CatalogSelectionError::UnknownModel)
}

fn default_model_for_harness<'a>(
    ctx: &'a CatalogSelectionContext<'_>,
    harness_id: &HarnessId,
) -> Option<&'a CatalogModel> {
    ctx.models.iter().find(|spec| {
        spec.harness == *harness_id
            && ctx.is_chat_compatible(&spec.harness, &spec.id, &spec.supported_efforts)
    })
}

#[cfg(test)]
mod tests {
    use super::{
        CatalogSelectionContext, CatalogSelectionError, ConversationConfig, resolve_config,
        validate_selection, wire_to_effort,
    };
    use crate::harness_policy::{HarnessPolicy, test_support::test_harness_policy};
    use beamshift_contracts::{
        CUSTOM_MODEL_DEFAULT_EFFORT, CUSTOM_MODEL_FALLBACK_EFFORTS, HarnessId, ReasoningEffortLevel,
    };
    use beamshift_core::ledger::ReasoningEffort;
    use beamshift_core::manager_catalog::CatalogModel;
    use beamshift_core::model_curation::{
        ModelCurationConfig, ModelCurationEntry, ModelCurationSource,
    };
    use std::error::Error;

    fn selection_ctx<'a>(
        harnesses: &'a HarnessPolicy,
        models: &'a [CatalogModel],
        uncurated_models: &'a [CatalogModel],
        curation: &'a ModelCurationConfig,
    ) -> CatalogSelectionContext<'a> {
        CatalogSelectionContext {
            harnesses,
            allowed: &[],
            models,
            uncurated_models,
            curation,
            metadata: None,
        }
    }

    type CatalogTestError = Box<dyn Error>;

    fn make_model(
        harness: &HarnessId,
        id: &str,
        default_effort: ReasoningEffort,
        supported_efforts: Vec<ReasoningEffort>,
    ) -> CatalogModel {
        CatalogModel {
            harness: harness.clone(),
            id: id.to_owned(),
            name: id.to_owned(),
            provider: None,
            context: None,
            default_effort,
            supported_efforts,
        }
    }

    #[test]
    fn explicit_harness_accepts_custom_slug_with_empty_catalog_or_cross_harness_overlap()
    -> Result<(), CatalogTestError> {
        let harnesses = test_harness_policy()?;
        let cc = HarnessId::parse("cc")?;
        let pi = HarnessId::parse("pi")?;
        let custom_slug = "deepseek/deepseek-v4.1-flash-1214";

        let default_curation = ModelCurationConfig::default();
        let empty_ctx = selection_ctx(&harnesses, &[], &[], &default_curation);
        let empty_resolved = resolve_config(&empty_ctx, None, Some(&cc), Some(custom_slug), None)?;
        assert_eq!(
            empty_resolved,
            ConversationConfig {
                harness: cc.clone(),
                model: custom_slug.to_owned(),
                reasoning_effort: wire_to_effort(CUSTOM_MODEL_DEFAULT_EFFORT)?,
            }
        );

        for &effort in CUSTOM_MODEL_FALLBACK_EFFORTS {
            let resolved = resolve_config(
                &empty_ctx,
                None,
                Some(&cc),
                Some("  openai/gpt-5:free  "),
                Some(effort),
            )?;
            assert_eq!(resolved.harness, cc);
            assert_eq!(resolved.model, "openai/gpt-5:free");
            assert_eq!(resolved.reasoning_effort, wire_to_effort(effort)?);
        }

        let models = vec![
            make_model(
                &pi,
                custom_slug,
                ReasoningEffort::Low,
                vec![ReasoningEffort::Low, ReasoningEffort::Medium],
            ),
            make_model(
                &cc,
                "claude-sonnet-4-6",
                ReasoningEffort::High,
                vec![
                    ReasoningEffort::Low,
                    ReasoningEffort::Medium,
                    ReasoningEffort::High,
                ],
            ),
            make_model(
                &cc,
                "claude-opus-4-6",
                ReasoningEffort::High,
                vec![ReasoningEffort::High, ReasoningEffort::Maximum],
            ),
        ];

        let ctx = selection_ctx(&harnesses, &models, &models, &default_curation);
        let cross_harness = resolve_config(&ctx, None, Some(&cc), Some(custom_slug), None)?;
        assert_eq!(
            cross_harness,
            ConversationConfig {
                harness: cc.clone(),
                model: custom_slug.to_owned(),
                reasoning_effort: ReasoningEffort::High,
            }
        );

        let union_effort = resolve_config(
            &ctx,
            None,
            Some(&cc),
            Some(custom_slug),
            Some(ReasoningEffortLevel::Maximum),
        )?;
        assert_eq!(union_effort.reasoning_effort, ReasoningEffort::Maximum);

        assert_eq!(
            resolve_config(
                &ctx,
                None,
                Some(&cc),
                Some(custom_slug),
                Some(ReasoningEffortLevel::None),
            ),
            Err(CatalogSelectionError::UnsupportedReasoningEffort)
        );
        Ok(())
    }

    #[test]
    fn existing_custom_model_is_preserved_across_effort_and_harness_reuse()
    -> Result<(), CatalogTestError> {
        let harnesses = test_harness_policy()?;
        let cc = HarnessId::parse("cc")?;
        let pi = HarnessId::parse("pi")?;
        let models = vec![
            make_model(
                &cc,
                "claude-sonnet-4-6",
                ReasoningEffort::High,
                vec![
                    ReasoningEffort::Low,
                    ReasoningEffort::Medium,
                    ReasoningEffort::High,
                ],
            ),
            make_model(
                &pi,
                "pi-default",
                ReasoningEffort::Medium,
                vec![ReasoningEffort::Medium, ReasoningEffort::High],
            ),
        ];
        let existing = ConversationConfig {
            harness: cc.clone(),
            model: String::from("deepseek/deepseek-v4.1-flash-1214"),
            reasoning_effort: ReasoningEffort::Medium,
        };

        let default_curation = ModelCurationConfig::default();
        let ctx = selection_ctx(&harnesses, &models, &models, &default_curation);
        let effort_update = resolve_config(
            &ctx,
            Some(&existing),
            None,
            None,
            Some(ReasoningEffortLevel::Low),
        )?;
        assert_eq!(
            effort_update,
            ConversationConfig {
                harness: cc.clone(),
                model: String::from("deepseek/deepseek-v4.1-flash-1214"),
                reasoning_effort: ReasoningEffort::Low,
            }
        );

        let same_harness = resolve_config(&ctx, Some(&existing), Some(&cc), None, None)?;
        assert_eq!(same_harness, existing);

        let empty_ctx = selection_ctx(&harnesses, &[], &[], &default_curation);
        let same_with_empty_catalog = resolve_config(
            &empty_ctx,
            Some(&existing),
            None,
            None,
            Some(ReasoningEffortLevel::High),
        )?;
        assert_eq!(
            same_with_empty_catalog,
            ConversationConfig {
                harness: cc,
                model: String::from("deepseek/deepseek-v4.1-flash-1214"),
                reasoning_effort: ReasoningEffort::High,
            }
        );

        let switched_harness = resolve_config(&ctx, Some(&existing), Some(&pi), None, None)?;
        assert_eq!(
            switched_harness,
            ConversationConfig {
                harness: pi,
                model: String::from("pi-default"),
                reasoning_effort: ReasoningEffort::Medium,
            }
        );
        Ok(())
    }

    #[test]
    fn rejects_invalid_slugs_unregistered_harnesses_and_harnessless_unknown_models()
    -> Result<(), CatalogTestError> {
        let harnesses = test_harness_policy()?;
        let cc = HarnessId::parse("cc")?;
        let unknown = HarnessId::parse("missing-harness")?;
        let models = vec![make_model(
            &cc,
            "claude-sonnet-4-6",
            ReasoningEffort::High,
            vec![ReasoningEffort::Medium, ReasoningEffort::High],
        )];

        let default_curation = ModelCurationConfig::default();
        let ctx = selection_ctx(&harnesses, &models, &models, &default_curation);
        for invalid in [
            "",
            "   ",
            "-",
            "--system-prompt",
            "  -m",
            "bad model",
            "bad\nslug",
            "bad\0slug",
        ] {
            assert_eq!(
                validate_selection(&ctx, Some(&cc), Some(invalid), None),
                Err(CatalogSelectionError::InvalidModel)
            );
            assert_eq!(
                resolve_config(&ctx, None, Some(&cc), Some(invalid), None),
                Err(CatalogSelectionError::InvalidModel)
            );
        }

        assert_eq!(
            resolve_config(
                &ctx,
                None,
                None,
                Some("deepseek/deepseek-v4.1-flash-1214"),
                None,
            ),
            Err(CatalogSelectionError::UnknownModel)
        );
        let empty_ctx = selection_ctx(&harnesses, &[], &[], &default_curation);
        assert_eq!(
            resolve_config(
                &empty_ctx,
                None,
                None,
                Some("deepseek/deepseek-v4.1-flash-1214"),
                None,
            ),
            Err(CatalogSelectionError::CatalogUnavailable)
        );
        assert_eq!(
            resolve_config(
                &ctx,
                None,
                Some(&unknown),
                Some("deepseek/deepseek-v4.1-flash-1214"),
                None,
            ),
            Err(CatalogSelectionError::UnknownHarness)
        );
        Ok(())
    }

    #[test]
    fn curation_rejects_disabled_models_and_uses_uncurated_efforts() -> Result<(), CatalogTestError>
    {
        let harnesses = test_harness_policy()?;
        let cc = HarnessId::parse("cc")?;
        let discovered = vec![
            make_model(
                &cc,
                "claude-opus-4-6",
                ReasoningEffort::High,
                vec![ReasoningEffort::Medium, ReasoningEffort::High],
            ),
            make_model(
                &cc,
                "claude-sonnet-4-6",
                ReasoningEffort::High,
                vec![ReasoningEffort::High, ReasoningEffort::Maximum],
            ),
        ];
        let allowed_models = vec![discovered[0].clone()];
        let disabled_curation = ModelCurationConfig {
            enforce_allowlist: false,
            entries: vec![ModelCurationEntry {
                harness: cc.clone(),
                model_id: String::from("claude-sonnet-4-6"),
                source: ModelCurationSource::DiscoveredOverride,
                enabled: Some(false),
                display_name: None,
                provider: None,
                context: None,
                default_effort: None,
                supported_efforts: Vec::new(),
                updated_at: 100,
            }],
        };
        let disabled_ctx =
            selection_ctx(&harnesses, &allowed_models, &discovered, &disabled_curation);

        assert_eq!(
            resolve_config(
                &disabled_ctx,
                None,
                Some(&cc),
                Some("claude-sonnet-4-6"),
                None
            ),
            Err(CatalogSelectionError::ModelNotAllowed)
        );
        let custom_max = resolve_config(
            &disabled_ctx,
            None,
            Some(&cc),
            Some("arbitrary/custom-slug"),
            Some(ReasoningEffortLevel::Maximum),
        )?;
        assert_eq!(custom_max.reasoning_effort, ReasoningEffort::Maximum);
        Ok(())
    }

    #[test]
    fn curation_enforces_allowlist_and_distinguishes_allowlist_empty()
    -> Result<(), CatalogTestError> {
        let harnesses = test_harness_policy()?;
        let cc = HarnessId::parse("cc")?;
        let discovered = vec![make_model(
            &cc,
            "claude-opus-4-6",
            ReasoningEffort::High,
            vec![ReasoningEffort::Medium, ReasoningEffort::High],
        )];
        let allowlist_curation = ModelCurationConfig {
            enforce_allowlist: true,
            entries: vec![ModelCurationEntry {
                harness: cc.clone(),
                model_id: String::from("claude-opus-4-6"),
                source: ModelCurationSource::DiscoveredOverride,
                enabled: Some(true),
                display_name: None,
                provider: None,
                context: None,
                default_effort: None,
                supported_efforts: Vec::new(),
                updated_at: 100,
            }],
        };
        let allowlist_ctx =
            selection_ctx(&harnesses, &discovered, &discovered, &allowlist_curation);
        assert!(
            resolve_config(
                &allowlist_ctx,
                None,
                Some(&cc),
                Some("claude-opus-4-6"),
                None
            )
            .is_ok()
        );
        assert_eq!(
            resolve_config(
                &allowlist_ctx,
                None,
                Some(&cc),
                Some("arbitrary/custom-slug"),
                None
            ),
            Err(CatalogSelectionError::ModelNotAllowed)
        );

        let empty_allowlist = ModelCurationConfig {
            enforce_allowlist: true,
            entries: Vec::new(),
        };
        let empty_allowlist_ctx = selection_ctx(&harnesses, &[], &discovered, &empty_allowlist);
        assert_eq!(
            resolve_config(&empty_allowlist_ctx, None, None, None, None),
            Err(CatalogSelectionError::AllowlistEmpty)
        );
        assert_eq!(
            resolve_config(&empty_allowlist_ctx, None, Some(&cc), None, None),
            Err(CatalogSelectionError::AllowlistEmpty)
        );
        Ok(())
    }

    #[test]
    fn catalog_response_forwards_optional_provider_and_curation_flags()
    -> Result<(), CatalogTestError> {
        let harnesses = test_harness_policy()?;
        let pi = HarnessId::parse("pi")?;
        let mut with_provider = make_model(
            &pi,
            "openrouter/minimax/minimax-m2.5",
            ReasoningEffort::High,
            vec![ReasoningEffort::High],
        );
        with_provider.provider = Some(String::from("openrouter"));
        let without_provider = make_model(
            &pi,
            "standalone",
            ReasoningEffort::Medium,
            vec![ReasoningEffort::Medium],
        );
        let curation = ModelCurationConfig {
            enforce_allowlist: true,
            entries: vec![ModelCurationEntry {
                harness: pi.clone(),
                model_id: String::from("hidden-model"),
                source: ModelCurationSource::DiscoveredOverride,
                enabled: Some(false),
                display_name: None,
                provider: None,
                context: None,
                default_effort: None,
                supported_efforts: Vec::new(),
                updated_at: 100,
            }],
        };
        let discovery = crate::manager_vm::CatalogDiscoverySnapshot {
            discovering_harnesses: vec![pi.clone()],
            discovery_statuses: vec![beamshift_contracts::ModelDiscoveryStatusDto {
                stage: beamshift_contracts::ModelDiscoveryStage::BuildingVm,
                harnesses: vec![pi.clone()],
                nix: None,
                progress_bps: beamshift_contracts::ModelDiscoveryStage::BuildingVm.progress_bps(),
            }],
        };
        let response = super::catalog_response(
            &harnesses,
            std::slice::from_ref(&pi),
            &[with_provider, without_provider],
            &curation,
            &[],
            discovery.clone(),
        );
        assert_eq!(response.models.len(), 2);
        assert_eq!(response.models[0].provider.as_deref(), Some("openrouter"));
        assert_eq!(response.models[1].provider, None);
        assert_eq!(
            response.discovering_harnesses,
            discovery.discovering_harnesses
        );
        assert_eq!(response.discovery_statuses, discovery.discovery_statuses);
        assert!(response.enforce_allowlist);
        assert!(response.is_model_disabled(&pi, "hidden-model"));
        assert!(!response.is_model_disabled(&pi, "standalone"));
        Ok(())
    }
}
