// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::path::Path;
use std::sync::Arc;

use beamshift_contracts::{HarnessId, ReasoningEffortLevel, normalize_custom_model_slug};
use beamshift_core::ledger::{
    Block, BlockPayload, CasOutcome, Conversation, ConversationId, ConversationKind, LedgerStore,
    NewBlock, ObservedState,
};
use beamshift_core::manager_catalog::CatalogModel;
use beamshift_core::model_curation::ModelCurationConfig;
use beamshift_core::model_roles::{ModelRole, ModelRolesStore};
use beamshift_core::project::{ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::worktree::{WorktreeId, WorktreeStore};
use beamshift_ledger::agency::{send_admissible, unresumed_interrupt};
use beamshift_store::{LedgerError, SqliteStore, StoreError};
use tokio::sync::Mutex;
use tokio::task::{self, JoinError};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::harness_policy::HarnessPolicy;
use crate::manager_attachments::WORKSPACE_ATTACHMENTS_DIR;
use crate::manager_catalog::{
    CatalogSelectionContext, CatalogSelectionError, ConversationConfig, config_block,
    filter_allowed_models, load_catalog_curation_data, resolve_config, validate_existing_config,
    validate_selection,
};
use crate::manager_records::stored_config_to_conversation_config;
use crate::manager_runner::{
    coding_system_prompt, manager_system_prompt, resolve_project_dir, resolve_project_git_dir,
    resolve_vm_launch_mode, scratch_system_prompt,
};
use crate::manager_vm::{VmLaunchMode, workspace_dir_for};
use crate::model_identity::ModelAliasIndex;
use crate::model_roles::{RoleResolutionContext, resolve_role_chain};

pub(crate) const MAX_CAS_ATTEMPTS: usize = 8;
pub(crate) const SERVER_SHUTTING_DOWN_DETAIL: &str = "server shutting down";

pub(crate) struct SelectionOverride {
    pub(crate) harness: Option<HarnessId>,
    pub(crate) model: Option<String>,
    pub(crate) reasoning_effort: Option<ReasoningEffortLevel>,
}

impl SelectionOverride {
    pub(crate) const fn is_present(&self) -> bool {
        self.harness.is_some() || self.model.is_some() || self.reasoning_effort.is_some()
    }
}

pub(crate) struct AllowedCatalog<'a> {
    pub(crate) harnesses: &'a HarnessPolicy,
    pub(crate) allowed: &'a [HarnessId],
    pub(crate) models: &'a [CatalogModel],
    pub(crate) all_effective_models: &'a [CatalogModel],
    pub(crate) discovered: &'a [CatalogModel],
    pub(crate) curation: &'a ModelCurationConfig,
}

impl AllowedCatalog<'_> {
    #[must_use]
    pub(crate) fn selection_ctx(&self) -> CatalogSelectionContext<'_> {
        CatalogSelectionContext {
            harnesses: self.harnesses,
            models: self.models,
            uncurated_models: self.discovered,
            curation: self.curation,
        }
    }
}

pub(crate) struct LoadedAllowedCatalog {
    pub(crate) allowed: Vec<HarnessId>,
    pub(crate) models: Vec<CatalogModel>,
    pub(crate) all_effective_models: Vec<CatalogModel>,
    pub(crate) discovered: Vec<CatalogModel>,
    pub(crate) curation: ModelCurationConfig,
}

impl LoadedAllowedCatalog {
    pub(crate) fn as_ref<'a>(&'a self, harnesses: &'a HarnessPolicy) -> AllowedCatalog<'a> {
        AllowedCatalog {
            harnesses,
            allowed: &self.allowed,
            models: &self.models,
            all_effective_models: &self.all_effective_models,
            discovered: &self.discovered,
            curation: &self.curation,
        }
    }
}

#[derive(Debug)]
pub(crate) enum ConversationServiceError {
    ProjectNotFound,
    HarnessConsentRequired {
        harness: HarnessId,
        display_name: String,
    },
    InvalidSelection(CatalogSelectionError),
    ShuttingDown,
    Store(StoreError),
    Task(JoinError),
}

impl fmt::Display for ConversationServiceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ProjectNotFound => formatter.write_str("Project not found."),
            Self::HarnessConsentRequired {
                harness,
                display_name,
            } => write!(
                formatter,
                "{display_name} ({harness}) requires consent before use."
            ),
            Self::InvalidSelection(err) => err.fmt(formatter),
            Self::ShuttingDown => formatter.write_str(SERVER_SHUTTING_DOWN_DETAIL),
            Self::Store(_) | Self::Task(_) => {
                formatter.write_str("Failed to access manager conversation storage.")
            }
        }
    }
}

impl Error for ConversationServiceError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidSelection(err) => Some(err),
            Self::Store(err) => Some(err),
            Self::Task(err) => Some(err),
            Self::ProjectNotFound | Self::HarnessConsentRequired { .. } | Self::ShuttingDown => {
                None
            }
        }
    }
}

pub(crate) enum WakeAppendAttempt {
    Appended,
    Busy,
    ConversationMissing,
    ConversationStopped,
    Conflict,
}

#[must_use]
pub(crate) fn observed_state(conversation: &Conversation, blocks: &[Block]) -> ObservedState {
    ObservedState {
        tail_block_id: blocks.last().map_or(0, |block| block.id.as_i64()),
        cursor_block_id: conversation.last_processed_block_id,
    }
}

pub(crate) fn ensure_project_exists(
    store: &SqliteStore,
    project_id: &ProjectId,
) -> Result<(), ConversationServiceError> {
    let project = store
        .get_project(project_id)
        .map_err(ConversationServiceError::Store)?;
    if project.is_some() {
        Ok(())
    } else {
        Err(ConversationServiceError::ProjectNotFound)
    }
}

pub(crate) fn ensure_manager_harness_allowed(
    harnesses: &HarnessPolicy,
    allowed: &[HarnessId],
    harness: &HarnessId,
) -> Result<(), ConversationServiceError> {
    if !harnesses.is_registered(harness) {
        return Err(ConversationServiceError::InvalidSelection(
            CatalogSelectionError::UnknownHarness,
        ));
    }
    if !harnesses.is_nonfree(harness) {
        return Ok(());
    }
    if !allowed.contains(harness) {
        return Err(ConversationServiceError::HarnessConsentRequired {
            harness: harness.clone(),
            display_name: harnesses.display_name(harness).to_owned(),
        });
    }
    Ok(())
}

pub(crate) fn load_allowed_catalog_models(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
) -> Result<LoadedAllowedCatalog, ConversationServiceError> {
    let allowed = harnesses
        .allowed_harnesses(store)
        .map_err(ConversationServiceError::Store)?;
    let data = load_catalog_curation_data(store).map_err(ConversationServiceError::Store)?;
    let models = filter_allowed_models(harnesses, data.effective.clone(), &allowed);
    Ok(LoadedAllowedCatalog {
        allowed,
        models,
        all_effective_models: data.effective,
        discovered: data.discovered,
        curation: data.curation,
    })
}

fn find_unconsented_model_harness<'a>(
    catalog: &'a AllowedCatalog<'_>,
    slug: &str,
) -> Option<&'a HarnessId> {
    catalog
        .all_effective_models
        .iter()
        .chain(catalog.discovered.iter())
        .find(|model| {
            model.id == slug
                && catalog.harnesses.is_registered(&model.harness)
                && !catalog.allowed.contains(&model.harness)
        })
        .map(|model| &model.harness)
        .or_else(|| {
            catalog
                .curation
                .entries
                .iter()
                .find(|entry| {
                    entry.model_id == slug
                        && catalog.harnesses.is_registered(&entry.harness)
                        && !catalog.allowed.contains(&entry.harness)
                })
                .map(|entry| &entry.harness)
        })
}

pub(crate) fn validate_selection_override(
    catalog: &AllowedCatalog<'_>,
    selection: &SelectionOverride,
) -> Result<(), ConversationServiceError> {
    if let Some(requested_harness) = selection.harness.as_ref() {
        ensure_manager_harness_allowed(catalog.harnesses, catalog.allowed, requested_harness)?;
    } else if let Some(raw_model) = selection.model.as_deref()
        && let Some(slug) = normalize_custom_model_slug(raw_model)
        && !catalog.models.iter().any(|model| model.id == slug)
        && let Some(unconsented) = find_unconsented_model_harness(catalog, slug)
    {
        ensure_manager_harness_allowed(catalog.harnesses, catalog.allowed, unconsented)?;
    }
    validate_selection(
        &catalog.selection_ctx(),
        selection.harness.as_ref(),
        selection.model.as_deref(),
        selection.reasoning_effort,
    )
    .map_err(ConversationServiceError::InvalidSelection)
}

pub(crate) fn ensure_existing_config_allowed(
    catalog: &AllowedCatalog<'_>,
    existing: &ConversationConfig,
) -> Result<ConversationConfig, ConversationServiceError> {
    ensure_manager_harness_allowed(catalog.harnesses, catalog.allowed, &existing.harness)?;
    validate_existing_config(&catalog.selection_ctx(), existing)
        .map_err(ConversationServiceError::InvalidSelection)
}

pub(crate) fn ensure_session_harness_usable(
    catalog: &AllowedCatalog<'_>,
    harness: &HarnessId,
) -> Result<(), ConversationServiceError> {
    ensure_manager_harness_allowed(catalog.harnesses, catalog.allowed, harness)?;
    let resolved = resolve_config(&catalog.selection_ctx(), None, Some(harness), None, None)
        .map_err(ConversationServiceError::InvalidSelection)?;
    ensure_manager_harness_allowed(catalog.harnesses, catalog.allowed, &resolved.harness)
}

pub(crate) fn resolve_selection_for_existing(
    catalog: &AllowedCatalog<'_>,
    existing: Option<&ConversationConfig>,
    selection: &SelectionOverride,
) -> Result<ConversationConfig, ConversationServiceError> {
    if let Some(requested_harness) = selection.harness.as_ref() {
        ensure_manager_harness_allowed(catalog.harnesses, catalog.allowed, requested_harness)?;
    } else if selection.model.is_none()
        && let Some(active) = existing
    {
        ensure_manager_harness_allowed(catalog.harnesses, catalog.allowed, &active.harness)?;
    } else if let Some(raw_model) = selection.model.as_deref()
        && let Some(slug) = normalize_custom_model_slug(raw_model)
        && !catalog.models.iter().any(|model| model.id == slug)
        && let Some(unconsented) = find_unconsented_model_harness(catalog, slug)
    {
        ensure_manager_harness_allowed(catalog.harnesses, catalog.allowed, unconsented)?;
    }
    let resolved = resolve_config(
        &catalog.selection_ctx(),
        existing,
        selection.harness.as_ref(),
        selection.model.as_deref(),
        selection.reasoning_effort,
    )
    .map_err(ConversationServiceError::InvalidSelection)?;
    ensure_manager_harness_allowed(catalog.harnesses, catalog.allowed, &resolved.harness)?;
    Ok(resolved)
}

fn latest_allowed_project_config(
    store: &SqliteStore,
    catalog: &AllowedCatalog<'_>,
    project_id: &ProjectId,
    kind: ConversationKind,
) -> Result<Option<ConversationConfig>, ConversationServiceError> {
    let stored = store
        .latest_project_conversation_config_by_kind(project_id, kind)
        .map_err(ConversationServiceError::Store)?;
    let Some(config) = stored.and_then(stored_config_to_conversation_config) else {
        return Ok(None);
    };
    if ensure_manager_harness_allowed(catalog.harnesses, catalog.allowed, &config.harness).is_err()
        || normalize_custom_model_slug(&config.model).is_none()
    {
        return Ok(None);
    }
    Ok(Some(config))
}

fn latest_allowed_scratch_config(
    store: &SqliteStore,
    catalog: &AllowedCatalog<'_>,
) -> Result<Option<ConversationConfig>, ConversationServiceError> {
    let stored = store
        .latest_scratch_conversation_config()
        .map_err(ConversationServiceError::Store)?;
    let Some(config) = stored.and_then(stored_config_to_conversation_config) else {
        return Ok(None);
    };
    if ensure_manager_harness_allowed(catalog.harnesses, catalog.allowed, &config.harness).is_err()
        || normalize_custom_model_slug(&config.model).is_none()
    {
        return Ok(None);
    }
    Ok(Some(config))
}

fn configured_orchestrator_candidates(
    store: &SqliteStore,
    catalog: &AllowedCatalog<'_>,
) -> Result<Vec<ConversationConfig>, ConversationServiceError> {
    let Some(entries) = store
        .get_model_role_default(ModelRole::SessionOrchestrator)
        .map_err(ConversationServiceError::Store)?
    else {
        return Ok(Vec::new());
    };
    let aliases = ModelAliasIndex::load(store).map_err(ConversationServiceError::Store)?;
    let role_ctx = RoleResolutionContext {
        harnesses: catalog.harnesses,
        allowed: catalog.allowed,
        allowed_models: catalog.models,
        aliases: &aliases,
        curation: catalog.curation,
    };
    let chain = resolve_role_chain(ModelRole::SessionOrchestrator, &role_ctx, &entries, None);
    Ok(chain
        .candidates
        .into_iter()
        .map(|target| ConversationConfig {
            harness: target.harness,
            model: target.model_id,
            reasoning_effort: target.reasoning_effort,
        })
        .collect())
}

fn resolve_from_fallback_candidates(
    selection_ctx: &CatalogSelectionContext<'_>,
    selection: &SelectionOverride,
    candidates: &[ConversationConfig],
) -> Result<ConversationConfig, ConversationServiceError> {
    let resolve_with = |existing: Option<&ConversationConfig>| {
        resolve_config(
            selection_ctx,
            existing,
            selection.harness.as_ref(),
            selection.model.as_deref(),
            selection.reasoning_effort,
        )
    };
    for candidate in candidates {
        match resolve_with(Some(candidate)) {
            Ok(config) => return Ok(config),
            Err(
                CatalogSelectionError::UnsupportedReasoningEffort
                | CatalogSelectionError::ModelNotAllowed
                | CatalogSelectionError::AllowlistEmpty,
            ) => {}
            Err(err) => return Err(ConversationServiceError::InvalidSelection(err)),
        }
    }
    resolve_with(None).map_err(ConversationServiceError::InvalidSelection)
}

pub(crate) fn resolve_initial_scratch_config(
    store: &SqliteStore,
    catalog: &AllowedCatalog<'_>,
    selection: &SelectionOverride,
) -> Result<ConversationConfig, ConversationServiceError> {
    validate_selection_override(catalog, selection)?;
    let mut candidates = Vec::new();
    if selection.harness.is_none() && selection.model.is_none() {
        candidates = configured_orchestrator_candidates(store, catalog)?;
        if candidates.is_empty()
            && let Some(latest) = latest_allowed_scratch_config(store, catalog)?
        {
            candidates.push(latest);
        }
    }
    let selection_ctx = catalog.selection_ctx();
    let initial_config = resolve_from_fallback_candidates(&selection_ctx, selection, &candidates)?;
    ensure_manager_harness_allowed(catalog.harnesses, catalog.allowed, &initial_config.harness)?;
    Ok(initial_config)
}

pub(crate) fn build_manager_system_prompt_block(
    store: &SqliteStore,
    project_id: &ProjectId,
) -> Result<NewBlock, ConversationServiceError> {
    let project = store
        .get_project(project_id)
        .map_err(ConversationServiceError::Store)?
        .ok_or(ConversationServiceError::ProjectNotFound)?;
    let primary_worktree = match project.source_kind {
        ProjectSourceKind::ManagedGit => store
            .get_primary_worktree(&project.id)
            .map_err(ConversationServiceError::Store)?,
        ProjectSourceKind::Local => None,
    };
    let has_git_repo = resolve_project_git_dir(&project).is_some();
    let has_project_dir = resolve_project_dir(&project, primary_worktree.as_ref()).is_some();
    let content = manager_system_prompt(has_git_repo, has_project_dir);
    Ok(NewBlock::hidden(BlockPayload::SystemPrompt { content }))
}

pub(crate) fn build_coding_system_prompt_block(
    store: &SqliteStore,
    project_id: &ProjectId,
    conv_id: ConversationId,
    worktree_id: Option<&WorktreeId>,
    workspace_dir: &Path,
) -> Result<Option<NewBlock>, ConversationServiceError> {
    let project = store
        .get_project(project_id)
        .map_err(ConversationServiceError::Store)?
        .ok_or(ConversationServiceError::ProjectNotFound)?;
    let project_dir = match resolve_vm_launch_mode(
        store,
        Some(&project),
        conv_id,
        ConversationKind::Coding,
        worktree_id,
    ) {
        Ok(VmLaunchMode::Coding { project_dir, .. }) => project_dir.path().to_path_buf(),
        Ok(_) | Err(_) => return Ok(None),
    };
    let Some(project_dir_str) = project_dir.to_str() else {
        return Ok(None);
    };
    let attachments_dir = workspace_dir.join(WORKSPACE_ATTACHMENTS_DIR);
    let Some(attachments_str) = attachments_dir.to_str() else {
        return Ok(None);
    };
    let content = coding_system_prompt(project_dir_str, attachments_str);
    Ok(Some(NewBlock::hidden(BlockPayload::SystemPrompt {
        content,
    })))
}

fn build_scratch_system_prompt_block(
    store: &SqliteStore,
    conv_id: ConversationId,
    scratch_dir: &str,
) -> Option<NewBlock> {
    let data_dir = store.path().parent()?;
    let attachments_dir = workspace_dir_for(data_dir, conv_id).join(WORKSPACE_ATTACHMENTS_DIR);
    let attachments_str = attachments_dir.to_str()?;
    let content = scratch_system_prompt(scratch_dir, attachments_str);
    Some(NewBlock::hidden(BlockPayload::SystemPrompt { content }))
}

pub(crate) fn commit_create_scratch_conversation(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    scratch_name: &str,
    scratch_dir: &str,
    selection: &SelectionOverride,
) -> Result<Conversation, ConversationServiceError> {
    let loaded = load_allowed_catalog_models(store, harnesses)?;
    let catalog = loaded.as_ref(harnesses);
    let cfg_block = resolve_initial_scratch_config(store, &catalog, selection).map(config_block)?;
    let (conversation, _) = store
        .create_scratch_conversation(scratch_name, scratch_dir, &[cfg_block])
        .map_err(ConversationServiceError::Store)?;
    if let Some(sys_block) = build_scratch_system_prompt_block(store, conversation.id, scratch_dir)
    {
        let ids = store
            .append_blocks(conversation.id, &[sys_block])
            .map_err(ConversationServiceError::Store)?;
        debug!(
            conversation_id = conversation.id.as_i64(),
            appended = ids.len(),
            "persisted initial scratch system prompt block"
        );
    }
    Ok(conversation)
}

pub(crate) fn resolve_initial_config(
    store: &SqliteStore,
    catalog: &AllowedCatalog<'_>,
    project_id: &ProjectId,
    kind: ConversationKind,
    selection: &SelectionOverride,
) -> Result<ConversationConfig, ConversationServiceError> {
    validate_selection_override(catalog, selection)?;
    let mut candidates = Vec::new();
    if selection.harness.is_none() && selection.model.is_none() {
        candidates = configured_orchestrator_candidates(store, catalog)?;
        if candidates.is_empty()
            && let Some(latest) = latest_allowed_project_config(store, catalog, project_id, kind)?
        {
            candidates.push(latest);
        }
    }
    let selection_ctx = catalog.selection_ctx();
    let initial_config = resolve_from_fallback_candidates(&selection_ctx, selection, &candidates)?;
    ensure_manager_harness_allowed(catalog.harnesses, catalog.allowed, &initial_config.harness)?;
    Ok(initial_config)
}

pub(crate) fn resolve_initial_config_block(
    store: &SqliteStore,
    catalog: &AllowedCatalog<'_>,
    project_id: &ProjectId,
    kind: ConversationKind,
    selection: &SelectionOverride,
) -> Result<NewBlock, ConversationServiceError> {
    resolve_initial_config(store, catalog, project_id, kind, selection).map(config_block)
}

pub(crate) fn resolve_project_conversation_config(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    project_id: &ProjectId,
    selection: &SelectionOverride,
) -> Result<ConversationConfig, ConversationServiceError> {
    resolve_project_conversation_config_for_kind(
        store,
        harnesses,
        project_id,
        ConversationKind::Manager,
        selection,
    )
}

pub(crate) fn resolve_project_conversation_config_for_kind(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    project_id: &ProjectId,
    kind: ConversationKind,
    selection: &SelectionOverride,
) -> Result<ConversationConfig, ConversationServiceError> {
    ensure_project_exists(store, project_id)?;
    let loaded = load_allowed_catalog_models(store, harnesses)?;
    let catalog = loaded.as_ref(harnesses);
    resolve_initial_config(store, &catalog, project_id, kind, selection)
}

pub(crate) fn prepare_project_conversation_config(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    project_id: &ProjectId,
    selection: &SelectionOverride,
) -> Result<NewBlock, ConversationServiceError> {
    resolve_project_conversation_config(store, harnesses, project_id, selection).map(config_block)
}

pub(crate) fn commit_create_conversation_for_kind(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    project_id: &ProjectId,
    kind: ConversationKind,
    worktree_id: Option<&WorktreeId>,
    selection: &SelectionOverride,
) -> Result<Conversation, ConversationServiceError> {
    let cfg_block =
        resolve_project_conversation_config_for_kind(store, harnesses, project_id, kind, selection)
            .map(config_block)?;
    if kind == ConversationKind::Coding {
        let (mut conversation, _) = store
            .create_conversation_with_settled_blocks_for_kind(
                project_id,
                kind,
                worktree_id,
                &[cfg_block],
            )
            .map_err(ConversationServiceError::Store)?;
        if let Some(data_dir) = store.path().parent() {
            let workspace_dir = workspace_dir_for(data_dir, conversation.id);
            if let Some(sys_block) = build_coding_system_prompt_block(
                store,
                project_id,
                conversation.id,
                worktree_id,
                &workspace_dir,
            )? {
                let ids = store
                    .append_blocks(conversation.id, &[sys_block])
                    .map_err(ConversationServiceError::Store)?;
                if let Some(&sys_id) = ids.last() {
                    let advance = store
                        .advance_cursor(conversation.id, sys_id)
                        .map_err(ConversationServiceError::Store)?;
                    debug!(
                        conversation_id = conversation.id.as_i64(),
                        sys_block_id = sys_id.as_i64(),
                        ?advance,
                        "persisted initial coding system prompt block"
                    );
                }
                if let Some(refreshed) = store
                    .get_conversation(conversation.id)
                    .map_err(ConversationServiceError::Store)?
                {
                    conversation = refreshed;
                }
            }
        }
        return Ok(conversation);
    }

    let sys_block = build_manager_system_prompt_block(store, project_id)?;
    let (conversation, _) = store
        .create_conversation_with_settled_blocks_for_kind(
            project_id,
            kind,
            worktree_id,
            &[cfg_block, sys_block],
        )
        .map_err(ConversationServiceError::Store)?;
    Ok(conversation)
}

pub(crate) async fn create_conversation_with_initial_wake(
    store: &Arc<SqliteStore>,
    harnesses: &Arc<HarnessPolicy>,
    project_lifecycle_lock: &Arc<Mutex<()>>,
    project_id: ProjectId,
    selection: SelectionOverride,
    wake_block: NewBlock,
    shutdown: &CancellationToken,
) -> Result<Conversation, ConversationServiceError> {
    let lifecycle_guard = tokio::select! {
        () = shutdown.cancelled() => return Err(ConversationServiceError::ShuttingDown),
        guard = project_lifecycle_lock.lock() => guard,
    };
    if shutdown.is_cancelled() {
        return Err(ConversationServiceError::ShuttingDown);
    }
    let store = Arc::clone(store);
    let harnesses = Arc::clone(harnesses);
    let conversation = task::spawn_blocking(move || {
        let cfg_block =
            prepare_project_conversation_config(&store, &harnesses, &project_id, &selection)?;
        let sys_block = build_manager_system_prompt_block(&store, &project_id)?;
        let (conversation, _) = store
            .create_conversation_with_blocks(&project_id, &[cfg_block, sys_block, wake_block])
            .map_err(ConversationServiceError::Store)?;
        Ok(conversation)
    })
    .await
    .map_err(ConversationServiceError::Task)??;
    drop(lifecycle_guard);
    Ok(conversation)
}

pub(crate) fn append_scheduled_wake_cas(
    store: &SqliteStore,
    conversation_id: ConversationId,
    wake_block: &NewBlock,
    defer_if_busy: bool,
    is_runner_active: impl Fn() -> bool,
) -> Result<WakeAppendAttempt, StoreError> {
    for _ in 0..MAX_CAS_ATTEMPTS {
        let Some(conversation) = store.get_conversation(conversation_id)? else {
            return Ok(WakeAppendAttempt::ConversationMissing);
        };
        let blocks = store.list_blocks(conversation_id)?;
        if unresumed_interrupt(&conversation, &blocks).is_some() {
            return Ok(WakeAppendAttempt::ConversationStopped);
        }
        let streaming_tails = store.list_streaming_tails(conversation_id)?;
        if is_runner_active()
            || !streaming_tails.is_empty()
            || !send_admissible(&conversation, &blocks)
            || defer_if_busy
        {
            return Ok(WakeAppendAttempt::Busy);
        }

        let observed = observed_state(&conversation, &blocks);
        match store.append_blocks_if_unchanged(
            conversation_id,
            observed,
            std::slice::from_ref(wake_block),
        ) {
            Ok(CasOutcome::Appended(_)) => return Ok(WakeAppendAttempt::Appended),
            Ok(CasOutcome::Stale { .. }) => {}
            Err(StoreError::Ledger(LedgerError::ConversationNotFound { .. })) => {
                return Ok(WakeAppendAttempt::ConversationMissing);
            }
            Err(err) => return Err(err),
        }
    }

    Ok(WakeAppendAttempt::Conflict)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use beamshift_contracts::HarnessId;
    use beamshift_core::ledger::{BlockPayload, ConversationKind, LedgerStore, ReasoningEffort};
    use beamshift_core::manager_catalog::{CatalogModel, CatalogWriteGate, ManagerCatalogStore};
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use beamshift_store::SqliteStore;
    use uuid::Uuid;

    use super::{
        SelectionOverride, commit_create_conversation_for_kind, commit_create_scratch_conversation,
    };
    use crate::harness_policy::test_support::test_harness_policy;
    use crate::ledger_projection::SealedSystemPrefix;
    use crate::manager_attachments::WORKSPACE_ATTACHMENTS_DIR;
    use crate::manager_vm::workspace_dir_for;

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(prefix: &str) -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
            fs::create_dir_all(&path)?;
            Ok(Self { path })
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.path)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(path = %self.path.display(), %err, "failed to clean up temp dir");
            }
        }
    }

    fn seed_conversation_test_project(
        dir: &TempDirGuard,
        store: &SqliteStore,
    ) -> Result<(ProjectId, PathBuf), Box<dyn std::error::Error>> {
        let pi = HarnessId::parse("pi")?;
        assert!(store.replace_harness_models_if_allowed(
            &pi,
            CatalogWriteGate::Unconditional,
            &[CatalogModel {
                harness: pi.clone(),
                id: String::from("pi-default"),
                name: String::from("Pi Default"),
                provider: None,
                context: None,
                default_effort: ReasoningEffort::Medium,
                supported_efforts: vec![ReasoningEffort::Medium],
            }],
        )?);
        let project_id = ProjectId::new("proj-sysprompt");
        let repo_root = dir.path.join("repo");
        fs::create_dir_all(repo_root.join("src"))?;
        fs::write(repo_root.join("src/lib.rs"), "pub fn ok() {}\n")?;
        let created_project = store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("SysPrompt"),
            root_path: repo_root.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(created_project.id, project_id);
        Ok((project_id, repo_root))
    }

    fn assert_sealed_static_prefix(
        store: &SqliteStore,
        conv_id: beamshift_core::ledger::ConversationId,
        expected_cursor: Option<i64>,
        required_substrings: &[&str],
    ) -> Result<(), Box<dyn std::error::Error>> {
        let blocks = store.list_blocks(conv_id)?;
        assert_eq!(blocks.len(), 2);
        assert!(!blocks[1].frontend_visible);
        assert!(matches!(
            blocks[1].payload,
            BlockPayload::SystemPrompt { .. }
        ));
        if let Some(cursor) = expected_cursor {
            assert_eq!(cursor, blocks[1].id.as_i64());
        }
        let prefix = SealedSystemPrefix::from_ledger(&blocks).ok_or("missing sealed prefix")?;
        for needle in required_substrings {
            assert!(prefix.as_str().contains(needle));
        }
        assert!(!prefix.as_str().contains("# Beamshift Engineering Guidance"));
        assert!(!prefix.as_str().contains("writing-rust"));
        Ok(())
    }

    #[test]
    fn conversation_creation_persists_static_base_system_prompt_for_manager_coding_and_scratch()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDirGuard::new("beamshift-conv-sysprompt")?;
        let store = SqliteStore::open(&dir.path)?;
        let harnesses = test_harness_policy()?;
        let (project_id, repo_root) = seed_conversation_test_project(&dir, &store)?;
        let empty_sel = SelectionOverride {
            harness: None,
            model: None,
            reasoning_effort: None,
        };

        let manager_conv = commit_create_conversation_for_kind(
            &store,
            &harnesses,
            &project_id,
            ConversationKind::Manager,
            None,
            &empty_sel,
        )?;
        assert_sealed_static_prefix(
            &store,
            manager_conv.id,
            Some(manager_conv.last_processed_block_id),
            &["Project Manager"],
        )?;

        let coding_conv = commit_create_conversation_for_kind(
            &store,
            &harnesses,
            &project_id,
            ConversationKind::Coding,
            None,
            &empty_sel,
        )?;
        let coding_att =
            workspace_dir_for(&dir.path, coding_conv.id).join(WORKSPACE_ATTACHMENTS_DIR);
        assert_sealed_static_prefix(
            &store,
            coding_conv.id,
            Some(coding_conv.last_processed_block_id),
            &[&repo_root.to_string_lossy(), &coding_att.to_string_lossy()],
        )?;

        let scratch_dir = dir.path.join("scratch-1");
        fs::create_dir_all(&scratch_dir)?;
        let scratch_conv = commit_create_scratch_conversation(
            &store,
            &harnesses,
            "scratch-1",
            &scratch_dir.to_string_lossy(),
            &empty_sel,
        )?;
        let scratch_att =
            workspace_dir_for(&dir.path, scratch_conv.id).join(WORKSPACE_ATTACHMENTS_DIR);
        assert_sealed_static_prefix(
            &store,
            scratch_conv.id,
            None,
            &[
                &scratch_dir.to_string_lossy(),
                &scratch_att.to_string_lossy(),
            ],
        )?;
        Ok(())
    }
}
