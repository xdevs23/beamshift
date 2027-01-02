// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;

use beamshift_contracts::llm::{
    CapabilityFeature, CapabilitySource, CatalogCapabilityRecord, LearnedCapabilityLimits,
    Modality, ModelCapabilities, ModelPricing, ProviderInstanceId, RequestKind,
    ResolvedCapabilities, WireFormat, resolve_capabilities, wire_format_for,
};
use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
use beamshift_core::ledger::{Block, BlockPayload, ReasoningEffort};
use beamshift_core::llm::{ProviderInstanceRecord, ProviderInstanceStore};
use beamshift_core::manager_catalog::CatalogModelMetadataStore;
use beamshift_core::model_roles::{ModelRole, RoleModelEntry};
use beamshift_store::{ProviderInstanceStoreError, SqliteStore, StoreError};

use crate::harness_policy::HarnessPolicy;
use crate::model_roles::{
    ResolvedRoleChain, ResolvedRoleTarget, RoleResolutionContext, RoleSkipReason,
    is_model_disabled_for_harness, resolve_role_chain,
};

use super::registry::ProviderRegistry;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelTarget {
    CliHarness {
        harness: HarnessId,
        model: String,
        effort: ReasoningEffortLevel,
    },
    NativeProvider {
        provider_instance_id: ProviderInstanceId,
        model_id: String,
        wire_format: WireFormat,
        effort: ReasoningEffortLevel,
    },
}

impl ModelTarget {
    #[must_use]
    pub const fn is_native(&self) -> bool {
        matches!(self, Self::NativeProvider { .. })
    }
}

#[derive(Debug)]
pub enum TargetResolutionError {
    UnknownTarget {
        harness: HarnessId,
    },
    ProviderDisabled {
        provider_instance_id: ProviderInstanceId,
    },
    UnsupportedRequestKind {
        provider_instance_id: ProviderInstanceId,
        request_kind: RequestKind,
    },
    Store(StoreError),
    ProviderStore(ProviderInstanceStoreError),
}

impl fmt::Display for TargetResolutionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownTarget { harness } => {
                write!(
                    formatter,
                    "execution target '{harness}' is neither a registered CLI harness nor an active native provider"
                )
            }
            Self::ProviderDisabled {
                provider_instance_id,
            } => write!(
                formatter,
                "native provider '{provider_instance_id}' is disabled"
            ),
            Self::UnsupportedRequestKind {
                provider_instance_id,
                request_kind,
            } => write!(
                formatter,
                "native provider '{provider_instance_id}' does not support request kind '{request_kind}'"
            ),
            Self::Store(err) => write!(formatter, "failed to load model metadata: {err}"),
            Self::ProviderStore(err) => {
                write!(formatter, "failed to load provider instance record: {err}")
            }
        }
    }
}

impl Error for TargetResolutionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Store(err) => Some(err),
            Self::ProviderStore(err) => Some(err),
            Self::UnknownTarget { .. }
            | Self::ProviderDisabled { .. }
            | Self::UnsupportedRequestKind { .. } => None,
        }
    }
}

pub fn resolve_model_target(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    providers: &ProviderRegistry,
    harness: &HarnessId,
    model_id: &str,
    effort: ReasoningEffortLevel,
    request_kind: RequestKind,
) -> Result<ModelTarget, TargetResolutionError> {
    if harnesses.is_registered(harness) {
        return Ok(ModelTarget::CliHarness {
            harness: harness.clone(),
            model: model_id.to_owned(),
            effort,
        });
    }

    let Ok(provider_instance_id) = ProviderInstanceId::parse(harness.as_str()) else {
        return Err(TargetResolutionError::UnknownTarget {
            harness: harness.clone(),
        });
    };

    let instance_record = store
        .get_provider_instance(&provider_instance_id)
        .map_err(TargetResolutionError::ProviderStore)?;
    let has_direct_backend = providers
        .has_registered_backend_or_factory(&provider_instance_id, instance_record.as_ref())?;
    if !has_direct_backend {
        return Err(TargetResolutionError::UnknownTarget {
            harness: harness.clone(),
        });
    }

    let wire_format = select_wire_format(
        store,
        harness,
        model_id,
        instance_record.as_ref(),
        request_kind,
    )?
    .ok_or_else(|| TargetResolutionError::UnsupportedRequestKind {
        provider_instance_id: provider_instance_id.clone(),
        request_kind,
    })?;

    Ok(ModelTarget::NativeProvider {
        provider_instance_id,
        model_id: model_id.to_owned(),
        wire_format,
        effort,
    })
}

trait RegistryResolutionExt {
    fn has_registered_backend_or_factory(
        &self,
        id: &ProviderInstanceId,
        record: Option<&ProviderInstanceRecord>,
    ) -> Result<bool, TargetResolutionError>;
}

impl RegistryResolutionExt for ProviderRegistry {
    fn has_registered_backend_or_factory(
        &self,
        id: &ProviderInstanceId,
        record: Option<&ProviderInstanceRecord>,
    ) -> Result<bool, TargetResolutionError> {
        if self.has_registered_instance(id) {
            if let Some(rec) = record
                && !rec.enabled
            {
                return Err(TargetResolutionError::ProviderDisabled {
                    provider_instance_id: id.clone(),
                });
            }
            return Ok(true);
        }
        let Some(rec) = record else {
            return Ok(false);
        };
        if !rec.enabled {
            return Err(TargetResolutionError::ProviderDisabled {
                provider_instance_id: id.clone(),
            });
        }
        Ok(self.has_factory(rec.kind))
    }
}

fn select_wire_format(
    store: &SqliteStore,
    harness: &HarnessId,
    model_id: &str,
    record: Option<&ProviderInstanceRecord>,
    request_kind: RequestKind,
) -> Result<Option<WireFormat>, TargetResolutionError> {
    let catalog_meta = store
        .get_catalog_model_metadata(harness, model_id)
        .map_err(TargetResolutionError::Store)?;
    let preferred = record.and_then(|rec| rec.config.default_wire_format);
    let mut supported: Vec<WireFormat> = catalog_meta
        .as_ref()
        .map(|meta| {
            meta.capabilities
                .supported_wire_formats
                .iter()
                .copied()
                .collect()
        })
        .unwrap_or_default();
    if let Some(declared_formats) = record
        .and_then(|rec| rec.config.declared_capabilities.as_ref())
        .and_then(|caps| caps.supported_wire_formats.as_ref())
    {
        supported = declared_formats.iter().copied().collect();
    }
    if supported.is_empty() {
        supported = match request_kind {
            RequestKind::Chat => vec![WireFormat::ChatCompletions, WireFormat::Responses],
            RequestKind::Decision => vec![WireFormat::Decisions],
            RequestKind::Embedding
            | RequestKind::Speech
            | RequestKind::Transcription
            | RequestKind::VoiceCall => Vec::new(),
        };
    }
    Ok(wire_format_for(request_kind, &supported, preferred))
}

#[derive(Debug, Clone)]
pub struct ResolvedNativeModelInfo {
    pub capabilities: ResolvedCapabilities,
    pub learned_limits: LearnedCapabilityLimits,
    pub pricing: Option<ModelPricing>,
}

fn default_native_chat_capabilities(wire_format: WireFormat) -> CatalogCapabilityRecord {
    let mut features = BTreeSet::new();
    features.extend([CapabilityFeature::ToolCalls, CapabilityFeature::Reasoning]);
    let capabilities = ModelCapabilities {
        input_modalities: BTreeSet::from([Modality::Text]),
        output_modalities: BTreeSet::from([Modality::Text]),
        request_kinds: BTreeSet::from([RequestKind::Chat]),
        supported_wire_formats: BTreeSet::from([wire_format]),
        features,
        priced: false,
        specializations: BTreeSet::new(),
        context_window: None,
        max_output_tokens: None,
        max_images_per_request: None,
        max_images_and_documents_per_request: None,
        max_image_bytes: None,
        max_pdf_bytes: None,
        max_pdf_pages: None,
        max_request_media_bytes: None,
        max_message_text: None,
    };
    CatalogCapabilityRecord {
        source: CapabilitySource::Inferred,
        capabilities,
    }
}

#[must_use]
pub fn latest_learned_limits_from_blocks(
    blocks: &[Block],
    provider_instance_id: &ProviderInstanceId,
    model_id: &str,
) -> LearnedCapabilityLimits {
    blocks
        .iter()
        .rev()
        .find_map(|block| match &block.payload {
            BlockPayload::ModelCapability(cap)
                if cap.provider_instance_id.as_ref() == Some(provider_instance_id)
                    && cap.model_id == model_id =>
            {
                Some(cap.learned_limits.clone())
            }
            _ => None,
        })
        .unwrap_or_default()
}

pub fn resolve_native_model_info(
    store: &SqliteStore,
    provider_instance_id: &ProviderInstanceId,
    model_id: &str,
    wire_format: WireFormat,
    extra_learned: Option<&LearnedCapabilityLimits>,
) -> Result<ResolvedNativeModelInfo, TargetResolutionError> {
    let harness = HarnessId::parse(provider_instance_id.as_str()).map_err(|_| {
        TargetResolutionError::ProviderDisabled {
            provider_instance_id: provider_instance_id.clone(),
        }
    })?;
    let instance_record = store
        .get_provider_instance(provider_instance_id)
        .map_err(TargetResolutionError::ProviderStore)?;
    let catalog_meta = store
        .get_catalog_model_metadata(&harness, model_id)
        .map_err(TargetResolutionError::Store)?;

    let declared = instance_record
        .as_ref()
        .and_then(|rec| rec.config.declared_capabilities.as_ref());
    let catalog_record = match &catalog_meta {
        Some(meta) => CatalogCapabilityRecord {
            source: meta.capability_source,
            capabilities: meta.capabilities.clone(),
        },
        None => default_native_chat_capabilities(wire_format),
    };
    let learned_limits = extra_learned.cloned().unwrap_or_default();
    let resolved = resolve_capabilities(
        wire_format,
        declared,
        Some(&catalog_record),
        Some(&learned_limits),
    );
    Ok(ResolvedNativeModelInfo {
        capabilities: resolved,
        learned_limits,
        pricing: catalog_meta.and_then(|meta| meta.pricing),
    })
}

pub fn resolve_role_chain_with_providers(
    role: ModelRole,
    store: &SqliteStore,
    ctx: &RoleResolutionContext<'_>,
    providers: Option<&ProviderRegistry>,
    entries: &[RoleModelEntry],
    conversation_target: Option<&ResolvedRoleTarget>,
) -> ResolvedRoleChain {
    let Some(providers) = providers else {
        return resolve_role_chain(role, ctx, entries, conversation_target);
    };

    let mut out = ResolvedRoleChain::default();
    let mut seen: BTreeSet<(HarnessId, String)> = BTreeSet::new();

    for entry in entries {
        let (harness, model_id, effort, from_conv) = match entry {
            RoleModelEntry::SameAsConversation => {
                let Some(conv) = conversation_target else {
                    out.skipped.push(RoleSkipReason::NoConversationTarget);
                    continue;
                };
                (
                    conv.harness.clone(),
                    conv.model_id.clone(),
                    conv.reasoning_effort,
                    true,
                )
            }
            RoleModelEntry::Specific {
                harness,
                model_id,
                reasoning_effort,
            } => (harness.clone(), model_id.clone(), *reasoning_effort, false),
        };

        if ctx.harnesses.is_registered(&harness) {
            let single =
                resolve_role_chain(role, ctx, std::slice::from_ref(entry), conversation_target);
            for candidate in single.candidates {
                if seen.insert((candidate.harness.clone(), candidate.model_id.clone())) {
                    if out.candidates.is_empty() {
                        out.primary_from_conversation = from_conv;
                        out.primary_effort_adjusted = single.primary_effort_adjusted;
                    }
                    out.candidates.push(candidate);
                }
            }
            out.skipped.extend(single.skipped);
            continue;
        }

        if let Ok(instance_id) = ProviderInstanceId::parse(harness.as_str())
            && providers.is_instance_available(store, &instance_id)
        {
            if is_model_disabled_for_harness(
                ctx.harnesses,
                ctx.aliases,
                ctx.curation,
                &harness,
                &model_id,
            ) {
                out.skipped
                    .push(RoleSkipReason::ModelNotAllowed { harness, model_id });
                continue;
            }
            let effective_effort = if role.prefers_lowest_effort() && from_conv {
                ReasoningEffort::None
            } else {
                effort
            };
            if seen.insert((harness.clone(), model_id.clone())) {
                if out.candidates.is_empty() {
                    out.primary_from_conversation = from_conv;
                }
                out.candidates.push(ResolvedRoleTarget {
                    harness,
                    model_id,
                    reasoning_effort: effective_effort,
                });
            }
        } else {
            out.skipped.push(RoleSkipReason::UnknownHarness { harness });
        }
    }

    out
}
