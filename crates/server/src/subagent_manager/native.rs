// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use beamshift_contracts::llm::{ProviderInstanceId, RequestKind};
use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
use beamshift_core::ledger::ReasoningEffort;
use beamshift_core::model_roles::{ModelRole, ModelRolesStore, RoleModelEntry};
use beamshift_core::subagent_invocation::{SubagentEffortSource, SubagentModelSource};
use beamshift_store::SqliteStore;

use crate::harness_policy::HarnessPolicy;
use crate::manager_catalog::{
    CatalogSelectionError, ConversationConfig, effort_to_wire, wire_to_effort,
};
use crate::model_execution::{
    NativeToolExecutor, ProviderRegistry, TurnExecutor, is_native_model_allowed_by_curation,
    resolve_role_chain_with_providers,
};
use crate::model_roles::{ResolvedRoleTarget, RoleResolutionContext, effective_role_entries};

use super::{
    ResolvedSubagentModelPlan, SubagentManager, SubagentRuntimeError,
    native_runner::{NativeSubagentLaunch, run_native_subagent_lifecycle},
};

impl SubagentManager {
    #[must_use]
    pub fn provider_registry(&self) -> &Arc<ProviderRegistry> {
        self.manager_runner.provider_registry()
    }

    #[must_use]
    pub(super) fn native_tool_executor(&self) -> Arc<dyn NativeToolExecutor> {
        self.manager_runner.native_tool_executor()
    }

    #[must_use]
    pub(super) fn turn_executor(&self) -> TurnExecutor {
        self.manager_runner.turn_executor()
    }

    #[must_use]
    pub(super) fn is_native_target_config(&self, config: &ConversationConfig) -> bool {
        let effort = effort_to_wire(config.reasoning_effort);
        self.turn_executor()
            .resolve_target(&config.harness, &config.model, effort, RequestKind::Chat)
            .is_ok_and(|target| target.is_native())
    }

    pub(super) fn promote_native_fallback_when_no_vm(
        &self,
        model_plan: &mut ResolvedSubagentModelPlan,
    ) -> bool {
        let mut iter = std::mem::take(&mut model_plan.fallback_candidates).into_iter();
        let mut promoted = None;
        for candidate in &mut iter {
            let cfg = ConversationConfig {
                harness: candidate.harness.clone(),
                model: candidate.model_id.clone(),
                reasoning_effort: candidate.reasoning_effort,
            };
            if self.is_native_target_config(&cfg) {
                promoted = Some(cfg);
                break;
            }
        }
        if let Some(cfg) = promoted {
            model_plan.config = cfg;
            model_plan.fallback_candidates = iter.collect();
            return true;
        }
        false
    }

    pub(super) fn spawn_native_lifecycle_task(self: &Arc<Self>, launch: NativeSubagentLaunch) {
        let subagent_id = launch.run.id;
        let manager = Arc::clone(self);
        let handle = self.tasks.spawn(async move {
            run_native_subagent_lifecycle(manager, launch).await;
        });
        tracing::debug!(
            subagent_id = subagent_id.as_i64(),
            task_id = %handle.id(),
            "spawned native subagent lifecycle task"
        );
    }
}

pub(super) struct NativeSubagentResolutionCtx<'a> {
    pub(super) store: &'a SqliteStore,
    pub(super) harnesses: &'a HarnessPolicy,
    pub(super) providers: &'a ProviderRegistry,
    pub(super) role_ctx: &'a RoleResolutionContext<'a>,
    pub(super) parent_config: Option<&'a ConversationConfig>,
    pub(super) reasoning_effort: Option<ReasoningEffortLevel>,
}

pub(super) fn try_resolve_native_explicit_model(
    ctx: &NativeSubagentResolutionCtx<'_>,
    raw_model: &str,
) -> Result<Option<ResolvedSubagentModelPlan>, SubagentRuntimeError> {
    let store = ctx.store;
    let harnesses = ctx.harnesses;
    let providers = ctx.providers;
    let role_ctx = ctx.role_ctx;
    let parent_config = ctx.parent_config;
    let reasoning_effort = ctx.reasoning_effort;
    let trimmed = raw_model.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let requested_effort = reasoning_effort
        .map(wire_to_effort)
        .transpose()
        .map_err(|source| SubagentRuntimeError::ConfigSelection { source })?;

    if let Some((prefix, rest)) = trimmed.split_once('/')
        && !rest.is_empty()
        && let Ok(instance_id) = ProviderInstanceId::parse(prefix)
        && providers.is_instance_available(store, &instance_id)
        && let Ok(harness) = HarnessId::parse(instance_id.as_str())
    {
        if !is_native_model_allowed_by_curation(
            harnesses,
            role_ctx.aliases,
            role_ctx.curation,
            &harness,
            rest,
        ) {
            return Err(SubagentRuntimeError::ConfigSelection {
                source: CatalogSelectionError::ModelNotAllowed,
            });
        }
        let effort = requested_effort.unwrap_or(ReasoningEffort::Medium);
        return Ok(Some(ResolvedSubagentModelPlan {
            config: ConversationConfig {
                harness,
                model: rest.to_owned(),
                reasoning_effort: effort,
            },
            model_source: SubagentModelSource::ExplicitOverride,
            effort_source: if requested_effort.is_some() {
                SubagentEffortSource::ExplicitOverride
            } else {
                SubagentEffortSource::ModelDefault
            },
            requested_effort,
            fallback_candidates: Vec::new(),
            model_role: None,
        }));
    }

    if let Some(parent) = parent_config
        && let Ok(instance_id) = ProviderInstanceId::parse(parent.harness.as_str())
        && providers.is_instance_available(store, &instance_id)
        && !harnesses.is_registered(&parent.harness)
    {
        if !is_native_model_allowed_by_curation(
            harnesses,
            role_ctx.aliases,
            role_ctx.curation,
            &parent.harness,
            trimmed,
        ) {
            return Err(SubagentRuntimeError::ConfigSelection {
                source: CatalogSelectionError::ModelNotAllowed,
            });
        }
        let effort = requested_effort.unwrap_or(parent.reasoning_effort);
        return Ok(Some(ResolvedSubagentModelPlan {
            config: ConversationConfig {
                harness: parent.harness.clone(),
                model: trimmed.to_owned(),
                reasoning_effort: effort,
            },
            model_source: SubagentModelSource::ExplicitOverride,
            effort_source: if requested_effort.is_some() {
                SubagentEffortSource::ExplicitOverride
            } else {
                SubagentEffortSource::InheritedFromParent
            },
            requested_effort,
            fallback_candidates: Vec::new(),
            model_role: None,
        }));
    }

    Ok(None)
}

pub(super) fn try_resolve_native_role_plan(
    ctx: &NativeSubagentResolutionCtx<'_>,
    role: ModelRole,
) -> Result<Option<ResolvedSubagentModelPlan>, SubagentRuntimeError> {
    let store = ctx.store;
    let providers = ctx.providers;
    let role_ctx = ctx.role_ctx;
    let parent_config = ctx.parent_config;
    let reasoning_effort = ctx.reasoning_effort;
    let defaults = store
        .list_model_role_defaults()
        .map_err(SubagentRuntimeError::Store)?;
    let stored_entries = defaults
        .iter()
        .find(|item| item.role == role)
        .map(|item| item.entries.as_slice());
    let override_effort = reasoning_effort
        .map(wire_to_effort)
        .transpose()
        .map_err(|source| SubagentRuntimeError::ConfigSelection { source })?;

    let has_stored_entries = stored_entries.is_some_and(|entries| !entries.is_empty());
    if !has_stored_entries && parent_config.is_none() && role.allows_same_as_conversation() {
        return Ok(None);
    }

    let raw_entries = effective_role_entries(role, stored_entries, role_ctx.allowed_models);
    let has_native_entry = raw_entries.iter().any(|entry| match entry {
        RoleModelEntry::SameAsConversation => parent_config.is_some_and(|cfg| {
            !role_ctx.harnesses.is_registered(&cfg.harness)
                && ProviderInstanceId::parse(cfg.harness.as_str())
                    .is_ok_and(|id| providers.is_instance_available(store, &id))
        }),
        RoleModelEntry::Specific { harness, .. } => {
            !role_ctx.harnesses.is_registered(harness)
                && ProviderInstanceId::parse(harness.as_str())
                    .is_ok_and(|id| providers.is_instance_available(store, &id))
        }
    });
    if !has_native_entry {
        return Ok(None);
    }

    let entries: Vec<RoleModelEntry> = match override_effort {
        Some(effort) => raw_entries
            .iter()
            .map(|entry| match entry {
                RoleModelEntry::SameAsConversation => RoleModelEntry::SameAsConversation,
                RoleModelEntry::Specific {
                    harness, model_id, ..
                } => RoleModelEntry::Specific {
                    harness: harness.clone(),
                    model_id: model_id.clone(),
                    reasoning_effort: effort,
                },
            })
            .collect(),
        None => raw_entries,
    };
    let parent_target = parent_config.map(|parent| ResolvedRoleTarget {
        harness: parent.harness.clone(),
        model_id: parent.model.clone(),
        reasoning_effort: override_effort.unwrap_or(parent.reasoning_effort),
    });
    let chain = resolve_role_chain_with_providers(
        role,
        store,
        role_ctx,
        Some(providers),
        &entries,
        parent_target.as_ref(),
    );
    let mut candidates = chain.candidates.into_iter();
    let Some(first) = candidates.next() else {
        return Ok(None);
    };
    let model_source = if chain.primary_from_conversation {
        SubagentModelSource::InheritedFromParent
    } else {
        SubagentModelSource::RoleDefault(role)
    };
    let effort_source = match override_effort {
        Some(_) => SubagentEffortSource::ExplicitOverride,
        None if chain.primary_from_conversation => SubagentEffortSource::InheritedFromParent,
        None if has_stored_entries => SubagentEffortSource::RoleDefault,
        None => SubagentEffortSource::ModelDefault,
    };
    Ok(Some(ResolvedSubagentModelPlan {
        config: ConversationConfig {
            harness: first.harness,
            model: first.model_id,
            reasoning_effort: first.reasoning_effort,
        },
        model_source,
        effort_source,
        requested_effort: override_effort,
        fallback_candidates: candidates.collect(),
        model_role: Some(role),
    }))
}

pub(super) fn try_resolve_native_parent_default(
    ctx: &NativeSubagentResolutionCtx<'_>,
    model_role: Option<ModelRole>,
) -> Result<Option<ResolvedSubagentModelPlan>, SubagentRuntimeError> {
    let store = ctx.store;
    let harnesses = ctx.harnesses;
    let providers = ctx.providers;
    let role_ctx = ctx.role_ctx;
    let parent_config = ctx.parent_config;
    let reasoning_effort = ctx.reasoning_effort;
    let Some(parent) = parent_config else {
        return Ok(None);
    };
    if harnesses.is_registered(&parent.harness) {
        return Ok(None);
    }
    let Ok(instance_id) = ProviderInstanceId::parse(parent.harness.as_str()) else {
        return Ok(None);
    };
    if !providers.is_instance_available(store, &instance_id) {
        return Ok(None);
    }
    if !is_native_model_allowed_by_curation(
        harnesses,
        role_ctx.aliases,
        role_ctx.curation,
        &parent.harness,
        &parent.model,
    ) {
        return Err(SubagentRuntimeError::ConfigSelection {
            source: CatalogSelectionError::ModelNotAllowed,
        });
    }
    let requested_effort = reasoning_effort
        .map(wire_to_effort)
        .transpose()
        .map_err(|source| SubagentRuntimeError::ConfigSelection { source })?;
    let effort = requested_effort.unwrap_or(parent.reasoning_effort);
    Ok(Some(ResolvedSubagentModelPlan {
        config: ConversationConfig {
            harness: parent.harness.clone(),
            model: parent.model.clone(),
            reasoning_effort: effort,
        },
        model_source: SubagentModelSource::InheritedFromParent,
        effort_source: if requested_effort.is_some() {
            SubagentEffortSource::ExplicitOverride
        } else {
            SubagentEffortSource::InheritedFromParent
        },
        requested_effort,
        fallback_candidates: Vec::new(),
        model_role,
    }))
}
