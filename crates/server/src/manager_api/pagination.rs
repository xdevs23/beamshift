// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::sync::Arc;

use axum::extract::{FromRef, Path, Query, State};
use axum::routing::get;
use axum::{Json, Router};
use beamshift_contracts::{
    ManagerBlockDto, ManagerBlocksPageResponse, ManagerBlocksTailResponse, ManagerTailDeltaDto,
    is_standalone_boundary_payload, oldest_cursor_block_id, slice_before_cursor_on_turn_boundary,
    slice_tail_on_turn_boundary, turn_boundary_indices,
};
use beamshift_core::access::{EffectiveRolePermissions, Permission};
use beamshift_core::ledger::{
    Block, BlockId, BlockPayload, Conversation, ConversationId, ConversationKind, ModelSwitchSeed,
    StoredConversationConfig, StreamingTail,
};
use beamshift_core::manager_catalog::CatalogModel;
use beamshift_core::project::ProjectId;
use beamshift_store::{LedgerError, LedgerReadView, SqliteStore, StoreError};
use serde::Deserialize;

use crate::api::ApiError;
use crate::auth::{
    AuthenticatedSession, require_project_permission, require_untargeted_permission,
};
use crate::harness_policy::HarnessPolicy;
use crate::manager_catalog::load_display_catalog_models;
use crate::manager_records::{
    blocks_to_dtos_with_context, blocks_to_incremental_dtos_with_context,
};
use crate::manager_runner::ManagerRunner;
use crate::manager_vm::ManagerVmPool;
use crate::routes::ServerContext;

use super::{
    ActiveConversationState, LiveStateInputs, ManagerApiError, ProjectConversationsQuery,
    ProjectMetadataQuery, assemble_conversation_live_state, build_scoped_conversation_dtos,
    ensure_scope_exists, load_scoped_conversation_by_kind, resolve_scoped_settings_and_commands,
    run_storage,
};

pub(super) const DEFAULT_PAGE_TARGET_TURNS: usize = 20;
pub(super) const DEFAULT_PAGE_TARGET_BLOCKS: usize = 120;
const MAX_PAGE_TARGET_BLOCKS: usize = 500;
const MIN_RAW_FETCH_LIMIT: usize = 64;
const MAX_RAW_WINDOW_SCAN: usize = 4096;
const MAX_TAIL_DELTA_BLOCKS: usize = 500;

#[derive(Debug, Deserialize)]
pub struct ConversationBlocksQuery {
    pub before_block_id: i64,
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub struct ConversationTailQuery {
    pub after_block_id: Option<i64>,
}

#[derive(Clone)]
pub struct PaginationApiState {
    pub store: Arc<SqliteStore>,
    pub harnesses: Arc<HarnessPolicy>,
    pub manager_runner: Arc<ManagerRunner>,
    pub manager_vms: Arc<ManagerVmPool>,
}

impl FromRef<Arc<ServerContext>> for PaginationApiState {
    fn from_ref(context: &Arc<ServerContext>) -> Self {
        Self {
            store: Arc::clone(&context.store),
            harnesses: Arc::clone(&context.harnesses),
            manager_runner: Arc::clone(&context.manager_runner),
            manager_vms: Arc::clone(&context.manager_vms),
        }
    }
}

pub fn pagination_routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    PaginationApiState: FromRef<S>,
{
    Router::new()
        .route(
            "/api/projects/{id}/manager/conversations/{conv_id}/blocks",
            get(get_conversation_blocks),
        )
        .route(
            "/api/projects/{id}/manager/conversations/{conv_id}/tail",
            get(get_conversation_tail),
        )
        .route(
            "/api/projects/{id}/sessions/conversations/{conv_id}/blocks",
            get(get_session_conversation_blocks),
        )
        .route(
            "/api/projects/{id}/sessions/conversations/{conv_id}/tail",
            get(get_session_conversation_tail),
        )
        .route(
            "/api/scratch/conversations/{conv_id}/blocks",
            get(get_scratch_conversation_blocks),
        )
        .route(
            "/api/scratch/conversations/{conv_id}/tail",
            get(get_scratch_conversation_tail),
        )
}

#[derive(Default)]
pub(super) struct PagedWindowDtos {
    pub blocks: Vec<ManagerBlockDto>,
    pub has_more_before: bool,
    pub oldest_loaded_block_id: Option<i64>,
    pub newest_loaded_block_id: Option<i64>,
}

pub(super) struct IncrementalTailDtos {
    pub reset_required: bool,
    pub blocks: Vec<ManagerBlockDto>,
    pub updated_blocks: Vec<ManagerBlockDto>,
    pub removed_block_ids: Vec<i64>,
    pub newest_loaded_block_id: Option<i64>,
}

pub(super) struct ConsistentLedgerRead<T> {
    pub conv: Conversation,
    pub raw_tails: Vec<StreamingTail>,
    pub latest_config: Option<StoredConversationConfig>,
    pub agency_blocks: Vec<Block>,
    pub is_running: bool,
    pub payload: T,
}

#[derive(Clone, Copy)]
enum WindowKind {
    Tail { flush_trailing_switch: bool },
    Older { before_block_id: BlockId },
}

struct WindowLoadParams<'a> {
    conv_id: ConversationId,
    kind: WindowKind,
    catalog_models: &'a [CatalogModel],
    mcp_schema_prefixes: &'a [&'a str],
    target_turns: usize,
    target_blocks: usize,
}

fn missing_tool_call_ids_for_results(blocks: &[Block]) -> Vec<BlockId> {
    let present_ids: HashSet<BlockId> = blocks.iter().map(|b| b.id).collect();
    blocks
        .iter()
        .filter_map(|block| match &block.payload {
            BlockPayload::ToolResult {
                source_block_id, ..
            } if !present_ids.contains(source_block_id) => Some(*source_block_id),
            _ => None,
        })
        .collect()
}

fn has_unresolved_external_ref(
    blocks: &[Block],
    min_included_id: i64,
    first_raw_id: BlockId,
) -> bool {
    blocks.iter().any(|block| {
        block.id.as_i64() >= min_included_id
            && block
                .payload
                .referenced_block_id()
                .is_some_and(|&ref_id| ref_id < first_raw_id)
    })
}

fn is_standalone_only(dtos: &[ManagerBlockDto]) -> bool {
    !dtos.is_empty()
        && dtos
            .iter()
            .all(|block| is_standalone_boundary_payload(&block.payload))
}

fn load_window_extra_tool_calls(
    view: &LedgerReadView<'_>,
    conv_id: ConversationId,
    raw_blocks: &[Block],
    at_scan_cap: bool,
    has_more_before: bool,
) -> Result<Vec<Block>, StoreError> {
    if !at_scan_cap || !has_more_before {
        return Ok(Vec::new());
    }
    let missing = missing_tool_call_ids_for_results(raw_blocks);
    if missing.is_empty() {
        return Ok(Vec::new());
    }
    view.list_blocks_by_ids(conv_id, &missing)
}

fn resolve_window_safe_start(
    dtos: &[ManagerBlockDto],
    boundaries: &[usize],
    has_more_before: bool,
    at_scan_cap: bool,
) -> Option<usize> {
    if !has_more_before {
        return Some(0);
    }
    if boundaries.len() <= 1 || is_standalone_only(&dtos[boundaries[1]..]) {
        return at_scan_cap.then_some(0);
    }
    Some(boundaries[1])
}

fn load_turn_aligned_window(
    view: &LedgerReadView<'_>,
    params: &WindowLoadParams<'_>,
) -> Result<PagedWindowDtos, StoreError> {
    let mut raw_limit = params
        .target_blocks
        .saturating_mul(2)
        .clamp(MIN_RAW_FETCH_LIMIT, MAX_RAW_WINDOW_SCAN);
    let flush_trailing_switch = match params.kind {
        WindowKind::Tail {
            flush_trailing_switch,
        } => flush_trailing_switch,
        WindowKind::Older { .. } => false,
    };

    loop {
        let page = match params.kind {
            WindowKind::Tail { .. } => view.list_blocks_tail(params.conv_id, raw_limit)?,
            WindowKind::Older { before_block_id } => {
                view.list_blocks_before(params.conv_id, before_block_id, raw_limit)?
            }
        };
        if page.blocks.is_empty() {
            return Ok(PagedWindowDtos::default());
        }
        let at_scan_cap = raw_limit >= MAX_RAW_WINDOW_SCAN;
        let seed = if page.has_more_before {
            view.model_switch_seed_before(params.conv_id, page.oldest_block_id)?
        } else {
            ModelSwitchSeed::default()
        };
        let extra_tool_calls = load_window_extra_tool_calls(
            view,
            params.conv_id,
            &page.blocks,
            at_scan_cap,
            page.has_more_before,
        )?;
        let raw_blocks = page.blocks;
        let dtos = blocks_to_dtos_with_context(
            raw_blocks.clone(),
            &extra_tool_calls,
            &seed,
            params.catalog_models,
            params.mcp_schema_prefixes,
            flush_trailing_switch,
        );
        let boundaries = turn_boundary_indices(&dtos);
        let Some(safe_start) =
            resolve_window_safe_start(&dtos, &boundaries, page.has_more_before, at_scan_cap)
        else {
            raw_limit = raw_limit.saturating_mul(2).min(MAX_RAW_WINDOW_SCAN);
            continue;
        };
        let safe_turns = if safe_start > 0 {
            boundaries.len().saturating_sub(1)
        } else {
            boundaries.len()
        };
        let safe_blocks = dtos.len().saturating_sub(safe_start);
        if page.has_more_before
            && !at_scan_cap
            && safe_turns < params.target_turns
            && safe_blocks < params.target_blocks
        {
            raw_limit = raw_limit.saturating_mul(2).min(MAX_RAW_WINDOW_SCAN);
            continue;
        }
        let slice = match params.kind {
            WindowKind::Tail { .. } => slice_tail_on_turn_boundary(
                &dtos[safe_start..],
                params.target_turns,
                params.target_blocks,
            ),
            WindowKind::Older { before_block_id } => slice_before_cursor_on_turn_boundary(
                &dtos[safe_start..],
                before_block_id.as_i64(),
                params.target_turns,
                params.target_blocks,
            ),
        };
        let oldest_loaded_block_id = oldest_cursor_block_id(slice.blocks);
        if page.has_more_before
            && !at_scan_cap
            && let (Some(first_raw_id), Some(min_included_id)) =
                (page.oldest_block_id, oldest_loaded_block_id)
            && has_unresolved_external_ref(&raw_blocks, min_included_id, first_raw_id)
        {
            raw_limit = raw_limit.saturating_mul(2).min(MAX_RAW_WINDOW_SCAN);
            continue;
        }
        let has_more_before = match oldest_loaded_block_id {
            Some(oldest) => view.has_visible_blocks_before(params.conv_id, BlockId::new(oldest))?,
            None => false,
        };
        return Ok(PagedWindowDtos {
            blocks: slice.blocks.to_vec(),
            has_more_before,
            oldest_loaded_block_id,
            newest_loaded_block_id: page.newest_block_id.map(BlockId::as_i64),
        });
    }
}

pub(super) fn read_consistent_active_tail(
    store: &SqliteStore,
    conv_id: ConversationId,
    runner_is_running: bool,
    catalog_models: Vec<CatalogModel>,
    mcp_schema_prefixes: Vec<String>,
) -> Result<ConsistentLedgerRead<PagedWindowDtos>, ManagerApiError> {
    store
        .read_ledger_snapshot(move |view| {
            let conv =
                view.get_conversation(conv_id)?
                    .ok_or(LedgerError::ConversationNotFound {
                        id: conv_id.as_i64(),
                    })?;
            let raw_tails = view.list_streaming_tails(conv_id)?;
            let latest_config = view.latest_conversation_config(conv_id)?;
            let agency_blocks = view.list_agency_tail_blocks(&conv)?;
            let is_running = !raw_tails.is_empty() || runner_is_running;
            let prefix_refs: Vec<&str> = mcp_schema_prefixes.iter().map(String::as_str).collect();
            let paged = load_turn_aligned_window(
                view,
                &WindowLoadParams {
                    conv_id,
                    kind: WindowKind::Tail {
                        flush_trailing_switch: !is_running,
                    },
                    catalog_models: &catalog_models,
                    mcp_schema_prefixes: &prefix_refs,
                    target_turns: DEFAULT_PAGE_TARGET_TURNS,
                    target_blocks: DEFAULT_PAGE_TARGET_BLOCKS,
                },
            )?;
            Ok(ConsistentLedgerRead {
                conv,
                raw_tails,
                latest_config,
                agency_blocks,
                is_running,
                payload: paged,
            })
        })
        .map_err(|err| ManagerApiError::from_store(&err))
}

fn load_incremental_tail_dtos(
    view: &LedgerReadView<'_>,
    conv_id: ConversationId,
    after_block_id: Option<BlockId>,
    catalog_models: &[CatalogModel],
    mcp_schema_prefixes: &[&str],
    is_running: bool,
) -> Result<IncrementalTailDtos, StoreError> {
    let Some(anchor) = after_block_id else {
        let latest = view.latest_conversation_block_id(conv_id)?;
        return Ok(IncrementalTailDtos {
            reset_required: latest.is_some(),
            blocks: Vec::new(),
            updated_blocks: Vec::new(),
            removed_block_ids: Vec::new(),
            newest_loaded_block_id: latest.map(BlockId::as_i64),
        });
    };

    let page = view.list_blocks_after_bounded(conv_id, anchor, MAX_TAIL_DELTA_BLOCKS)?;
    if !page.anchor_present || page.exceeded_limit {
        return Ok(IncrementalTailDtos {
            reset_required: true,
            blocks: Vec::new(),
            updated_blocks: Vec::new(),
            removed_block_ids: Vec::new(),
            newest_loaded_block_id: page.newest_block_id.map(BlockId::as_i64),
        });
    }

    let seed = view.model_switch_seed_before(conv_id, page.blocks.first().map(|b| b.id))?;

    let mut saw_flush_trigger = false;
    let mut config_before_trigger = false;
    for block in &page.blocks {
        if (block.frontend_visible && block.payload.is_turn_trigger())
            || matches!(block.payload, BlockPayload::TurnRetry { .. })
        {
            saw_flush_trigger = true;
            continue;
        }
        if !saw_flush_trigger && matches!(block.payload, BlockPayload::ConversationConfig { .. }) {
            config_before_trigger = true;
        }
    }

    let mut removed_block_ids = Vec::new();
    if config_before_trigger && let Some(prev_pending) = &seed.pending {
        removed_block_ids.push(prev_pending.block_id.as_i64());
    }

    let missing_tool_calls = missing_tool_call_ids_for_results(&page.blocks);
    let extra_tool_calls = if missing_tool_calls.is_empty() {
        Vec::new()
    } else {
        view.list_blocks_by_ids(conv_id, &missing_tool_calls)?
    };

    let projected = blocks_to_incremental_dtos_with_context(
        page.blocks,
        &extra_tool_calls,
        &seed,
        catalog_models,
        mcp_schema_prefixes,
        !is_running,
    );

    Ok(IncrementalTailDtos {
        reset_required: false,
        blocks: projected.blocks,
        updated_blocks: projected.updated_blocks,
        removed_block_ids,
        newest_loaded_block_id: page.newest_block_id.map(BlockId::as_i64),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConversationReadScope {
    Manager(ProjectId),
    Coding(ProjectId),
    Scratch,
}

impl ConversationReadScope {
    pub(crate) const fn kind(&self) -> ConversationKind {
        match self {
            Self::Manager(_) => ConversationKind::Manager,
            Self::Coding(_) => ConversationKind::Coding,
            Self::Scratch => ConversationKind::Scratch,
        }
    }

    pub(crate) const fn project_id(&self) -> Option<&ProjectId> {
        match self {
            Self::Manager(project_id) | Self::Coding(project_id) => Some(project_id),
            Self::Scratch => None,
        }
    }

    pub(crate) fn require_read(
        &self,
        permissions: &EffectiveRolePermissions,
    ) -> Result<(), ApiError> {
        match self {
            Self::Manager(project_id) => {
                require_project_permission(permissions, Permission::ProjectManagerRead, project_id)
            }
            Self::Coding(project_id) => {
                require_project_permission(permissions, Permission::ProjectVmRead, project_id)
            }
            Self::Scratch => require_untargeted_permission(permissions, Permission::HostScratchUse),
        }
    }
}

pub(crate) struct ConversationTailRequest {
    pub project_id: Option<ProjectId>,
    pub kind: ConversationKind,
    pub conv_id: ConversationId,
    pub after_block_id: Option<BlockId>,
}

async fn respond_with_blocks(
    session: &AuthenticatedSession,
    state: &PaginationApiState,
    scope: &ConversationReadScope,
    conv_id: ConversationId,
    query: &ConversationBlocksQuery,
) -> Result<Json<ManagerBlocksPageResponse>, ManagerApiError> {
    scope
        .require_read(&session.permissions)
        .map_err(ManagerApiError::Auth)?;
    load_conversation_blocks_for_kind(
        &state.store,
        &state.harnesses,
        scope.project_id().cloned(),
        scope.kind(),
        conv_id,
        BlockId::new(query.before_block_id),
        query.limit,
    )
    .await
    .map(Json)
}

async fn respond_with_tail(
    session: &AuthenticatedSession,
    state: &PaginationApiState,
    scope: &ConversationReadScope,
    conv_id: ConversationId,
    query: &ConversationTailQuery,
) -> Result<Json<ManagerBlocksTailResponse>, ManagerApiError> {
    scope
        .require_read(&session.permissions)
        .map_err(ManagerApiError::Auth)?;
    load_conversation_tail_for_kind(
        state,
        ConversationTailRequest {
            project_id: scope.project_id().cloned(),
            kind: scope.kind(),
            conv_id,
            after_block_id: query.after_block_id.map(BlockId::new),
        },
    )
    .await
    .map(Json)
}

async fn get_conversation_blocks(
    session: AuthenticatedSession,
    State(state): State<PaginationApiState>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
    Query(query): Query<ConversationBlocksQuery>,
) -> Result<Json<ManagerBlocksPageResponse>, ManagerApiError> {
    respond_with_blocks(
        &session,
        &state,
        &ConversationReadScope::Manager(ProjectId::new(project_id)),
        ConversationId::new(raw_conv_id),
        &query,
    )
    .await
}

async fn get_session_conversation_blocks(
    session: AuthenticatedSession,
    State(state): State<PaginationApiState>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
    Query(query): Query<ConversationBlocksQuery>,
) -> Result<Json<ManagerBlocksPageResponse>, ManagerApiError> {
    respond_with_blocks(
        &session,
        &state,
        &ConversationReadScope::Coding(ProjectId::new(project_id)),
        ConversationId::new(raw_conv_id),
        &query,
    )
    .await
}

async fn get_scratch_conversation_blocks(
    session: AuthenticatedSession,
    State(state): State<PaginationApiState>,
    Path(raw_conv_id): Path<i64>,
    Query(query): Query<ConversationBlocksQuery>,
) -> Result<Json<ManagerBlocksPageResponse>, ManagerApiError> {
    respond_with_blocks(
        &session,
        &state,
        &ConversationReadScope::Scratch,
        ConversationId::new(raw_conv_id),
        &query,
    )
    .await
}

async fn get_conversation_tail(
    session: AuthenticatedSession,
    State(state): State<PaginationApiState>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
    Query(query): Query<ConversationTailQuery>,
) -> Result<Json<ManagerBlocksTailResponse>, ManagerApiError> {
    respond_with_tail(
        &session,
        &state,
        &ConversationReadScope::Manager(ProjectId::new(project_id)),
        ConversationId::new(raw_conv_id),
        &query,
    )
    .await
}

async fn get_session_conversation_tail(
    session: AuthenticatedSession,
    State(state): State<PaginationApiState>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
    Query(query): Query<ConversationTailQuery>,
) -> Result<Json<ManagerBlocksTailResponse>, ManagerApiError> {
    respond_with_tail(
        &session,
        &state,
        &ConversationReadScope::Coding(ProjectId::new(project_id)),
        ConversationId::new(raw_conv_id),
        &query,
    )
    .await
}

async fn get_scratch_conversation_tail(
    session: AuthenticatedSession,
    State(state): State<PaginationApiState>,
    Path(raw_conv_id): Path<i64>,
    Query(query): Query<ConversationTailQuery>,
) -> Result<Json<ManagerBlocksTailResponse>, ManagerApiError> {
    respond_with_tail(
        &session,
        &state,
        &ConversationReadScope::Scratch,
        ConversationId::new(raw_conv_id),
        &query,
    )
    .await
}

pub(crate) async fn load_conversation_blocks_for_kind(
    store: &Arc<SqliteStore>,
    harnesses: &Arc<HarnessPolicy>,
    project_id: Option<ProjectId>,
    kind: ConversationKind,
    conv_id: ConversationId,
    before_block_id: BlockId,
    requested_limit: Option<usize>,
) -> Result<ManagerBlocksPageResponse, ManagerApiError> {
    let harnesses = Arc::clone(harnesses);
    run_storage(store, move |store| {
        ensure_scope_exists(store, project_id.as_ref())?;
        let conv = load_scoped_conversation_by_kind(store, project_id.as_ref(), kind, conv_id)?;
        let catalog_models =
            load_display_catalog_models(store).map_err(|err| ManagerApiError::from_store(&err))?;
        let mcp_schema_prefixes: Vec<String> = harnesses
            .mcp_schema_path_prefixes()
            .into_iter()
            .map(str::to_owned)
            .collect();
        let (target_turns, target_blocks) = match requested_limit {
            Some(limit) => {
                let blocks = limit.clamp(1, MAX_PAGE_TARGET_BLOCKS);
                (blocks, blocks)
            }
            None => (DEFAULT_PAGE_TARGET_TURNS, DEFAULT_PAGE_TARGET_BLOCKS),
        };
        let target_conv_id = conv.id;
        let page = store
            .read_ledger_snapshot(move |view| {
                let prefix_refs: Vec<&str> =
                    mcp_schema_prefixes.iter().map(String::as_str).collect();
                load_turn_aligned_window(
                    view,
                    &WindowLoadParams {
                        conv_id: target_conv_id,
                        kind: WindowKind::Older { before_block_id },
                        catalog_models: &catalog_models,
                        mcp_schema_prefixes: &prefix_refs,
                        target_turns,
                        target_blocks,
                    },
                )
            })
            .map_err(|err| ManagerApiError::from_store(&err))?;
        Ok(ManagerBlocksPageResponse {
            conversation_id: conv.id.as_i64(),
            blocks: page.blocks,
            has_more_before: page.has_more_before,
            oldest_loaded_block_id: page.oldest_loaded_block_id,
        })
    })
    .await
}

pub(crate) async fn load_conversation_tail_for_kind(
    state: &PaginationApiState,
    request: ConversationTailRequest,
) -> Result<ManagerBlocksTailResponse, ManagerApiError> {
    let manager_runner = Arc::clone(&state.manager_runner);
    let harnesses = Arc::clone(&state.harnesses);
    let conv_id = request.conv_id;
    let mut response = run_storage(&state.store, move |store| {
        load_conversation_tail_sync(store, &manager_runner, &harnesses, &request)
    })
    .await?;
    response.owning_vm = state.manager_vms.owning_vm(conv_id).await;
    Ok(response)
}

fn read_consistent_incremental_tail(
    store: &SqliteStore,
    conv_id: ConversationId,
    after_block_id: Option<BlockId>,
    runner_is_running: bool,
    catalog_models: Vec<CatalogModel>,
    mcp_schema_prefixes: Vec<String>,
) -> Result<ConsistentLedgerRead<IncrementalTailDtos>, ManagerApiError> {
    store
        .read_ledger_snapshot(move |view| {
            let fresh_conv =
                view.get_conversation(conv_id)?
                    .ok_or(LedgerError::ConversationNotFound {
                        id: conv_id.as_i64(),
                    })?;
            let raw_tails = view.list_streaming_tails(conv_id)?;
            let latest_config = view.latest_conversation_config(conv_id)?;
            let agency_blocks = view.list_agency_tail_blocks(&fresh_conv)?;
            let is_running = !raw_tails.is_empty() || runner_is_running;
            let prefix_refs: Vec<&str> = mcp_schema_prefixes.iter().map(String::as_str).collect();
            let tail = load_incremental_tail_dtos(
                view,
                conv_id,
                after_block_id,
                &catalog_models,
                &prefix_refs,
                is_running,
            )?;
            Ok(ConsistentLedgerRead {
                conv: fresh_conv,
                raw_tails,
                latest_config,
                agency_blocks,
                is_running,
                payload: tail,
            })
        })
        .map_err(|err| ManagerApiError::from_store(&err))
}

fn load_conversation_tail_sync(
    store: &SqliteStore,
    manager_runner: &ManagerRunner,
    harnesses: &HarnessPolicy,
    request: &ConversationTailRequest,
) -> Result<ManagerBlocksTailResponse, ManagerApiError> {
    ensure_scope_exists(store, request.project_id.as_ref())?;
    let conv = load_scoped_conversation_by_kind(
        store,
        request.project_id.as_ref(),
        request.kind,
        request.conv_id,
    )?;
    let catalog_models =
        load_display_catalog_models(store).map_err(|err| ManagerApiError::from_store(&err))?;
    let mcp_schema_prefixes: Vec<String> = harnesses
        .mcp_schema_path_prefixes()
        .into_iter()
        .map(str::to_owned)
        .collect();
    let runner_is_running = manager_runner.is_turn_running(conv.id);
    let read = read_consistent_incremental_tail(
        store,
        conv.id,
        request.after_block_id,
        runner_is_running,
        catalog_models,
        mcp_schema_prefixes.clone(),
    )?;

    let prefix_refs: Vec<&str> = mcp_schema_prefixes.iter().map(String::as_str).collect();
    let tail = read.payload;
    let live: ActiveConversationState = assemble_conversation_live_state(
        store,
        manager_runner,
        LiveStateInputs {
            project_id: request.project_id.as_ref(),
            conv: &read.conv,
            raw_tails: read.raw_tails,
            latest_config: read.latest_config,
            agency_blocks: &read.agency_blocks,
            is_running: read.is_running,
            mcp_schema_prefixes: &prefix_refs,
        },
    )?;
    let (latest_project_settings, available_commands) = resolve_scoped_settings_and_commands(
        store,
        manager_runner,
        harnesses,
        &ProjectMetadataQuery {
            project_id: request.project_id.as_ref(),
            kind: request.kind,
            active_id: Some(read.conv.id),
            active_settings: live.settings.as_ref(),
        },
    )?;
    let (conversations, active_conversation) = build_scoped_conversation_dtos(
        store,
        manager_runner,
        harnesses,
        &ProjectConversationsQuery {
            project_id: request.project_id.as_ref(),
            kind: request.kind,
            active_id: Some(read.conv.id),
            active_is_busy: live.is_running || live.has_background_work,
        },
    )?;

    Ok(ManagerBlocksTailResponse {
        conversation_id: read.conv.id.as_i64(),
        delta: ManagerTailDeltaDto {
            reset_required: tail.reset_required,
            blocks: tail.blocks,
            updated_blocks: tail.updated_blocks,
            removed_block_ids: tail.removed_block_ids,
            newest_loaded_block_id: tail.newest_loaded_block_id,
        },
        conversations,
        active_conversation,
        streaming_tails: live.streaming_tails,
        queued_messages: live.queued_messages,
        queued_parked_by_stop: live.queued_parked_by_stop,
        settings: live.settings,
        latest_project_settings,
        is_running: live.is_running,
        has_background_work: live.has_background_work,
        background_tasks: live.background_tasks,
        run_status: live.run_status,
        subagents: live.subagents,
        recovery: live.recovery,
        available_commands,
        context_usage: live.context_usage,
        session_spend: live.session_spend,
        ..ManagerBlocksTailResponse::default()
    })
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{
        HarnessId, ManagerBlockDto, ManagerBlockPayloadDto, ManagerBlocksTailResponse,
        ManagerRecoveryTargetKind, ManagerRole, ManagerTurnRecoveryDto,
    };
    use beamshift_core::ledger::{
        BlockId, BlockPayload, CompactionCause, ConversationId, ConversationKind, LedgerStore,
        NewBlock, ReasoningEffort, RenderVersion, Role, StatusKind,
    };
    use beamshift_core::manager_catalog::{CatalogModel, CatalogWriteGate, ManagerCatalogStore};
    use beamshift_core::project::ProjectId;
    use serde_json::json;
    use std::collections::{HashMap, HashSet};
    use std::sync::Arc;

    use super::{
        ConversationTailRequest, MAX_TAIL_DELTA_BLOCKS, PaginationApiState,
        load_conversation_blocks_for_kind, load_conversation_tail_for_kind,
    };
    use crate::manager_api::delete_conversation_tests::{
        DeleteTestError, TestManagerFixture, create_test_project, load_conversation_response,
    };

    fn seed_catalog_models(
        fixture: &TestManagerFixture,
    ) -> Result<(HarnessId, HarnessId, HarnessId), DeleteTestError> {
        let cc = HarnessId::parse("cc")?;
        let agy = HarnessId::parse("agy")?;
        let pi = HarnessId::parse("pi")?;
        assert!(fixture.store.replace_harness_models_if_allowed(
            &cc,
            CatalogWriteGate::Unconditional,
            &[CatalogModel {
                harness: cc.clone(),
                id: String::from("cc-alpha"),
                name: String::from("Alpha"),
                provider: None,
                context: None,
                default_effort: ReasoningEffort::Medium,
                supported_efforts: vec![ReasoningEffort::Medium, ReasoningEffort::High],
            }],
        )?);
        assert!(fixture.store.replace_harness_models_if_allowed(
            &agy,
            CatalogWriteGate::Unconditional,
            &[CatalogModel {
                harness: agy.clone(),
                id: String::from("agy-beta"),
                name: String::from("Beta"),
                provider: None,
                context: None,
                default_effort: ReasoningEffort::High,
                supported_efforts: vec![ReasoningEffort::Medium, ReasoningEffort::High],
            }],
        )?);
        assert!(fixture.store.replace_harness_models_if_allowed(
            &pi,
            CatalogWriteGate::Unconditional,
            &[CatalogModel {
                harness: pi.clone(),
                id: String::from("pi-gamma"),
                name: String::from("Gamma"),
                provider: None,
                context: None,
                default_effort: ReasoningEffort::Medium,
                supported_efforts: vec![ReasoningEffort::Medium, ReasoningEffort::High],
            }],
        )?);
        Ok((cc, agy, pi))
    }

    fn seed_long_conversation_with_handoff(
        fixture: &TestManagerFixture,
        project_slug: &str,
        turn_count: usize,
        handoff_turn: usize,
    ) -> Result<(ProjectId, ConversationId, Vec<BlockId>, HarnessId), DeleteTestError> {
        let (cc, agy, _) = seed_catalog_models(fixture)?;
        let project_id = create_test_project(&fixture.store, project_slug, &fixture.dir.path)?;
        let mut initial_blocks = vec![NewBlock::hidden(BlockPayload::ConversationConfig {
            harness: cc.as_str().to_owned(),
            model: String::from("cc-alpha"),
            reasoning_effort: ReasoningEffort::Medium,
        })];
        for turn in 0..turn_count {
            if turn == handoff_turn {
                initial_blocks.push(NewBlock::hidden(BlockPayload::ConversationConfig {
                    harness: agy.as_str().to_owned(),
                    model: String::from("agy-beta"),
                    reasoning_effort: ReasoningEffort::High,
                }));
            }
            initial_blocks.push(NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: format!("question {turn}"),
                queued_from: None,
            }));
            if turn == handoff_turn {
                initial_blocks.push(NewBlock::visible(BlockPayload::Status {
                    kind: StatusKind::Compacted {
                        cause: CompactionCause::Handoff {
                            from_harness: cc.clone(),
                        },
                    },
                }));
            }
            initial_blocks.push(NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: format!("answer {turn}"),
                queued_from: None,
            }));
        }
        let (conv, ids) = fixture
            .store
            .create_conversation_with_settled_blocks(&project_id, &initial_blocks)?;
        let queued_ids = fixture.store.append_blocks(
            conv.id,
            &[NewBlock::hidden(BlockPayload::QueuedUserMessage {
                content: String::from("queued follow-up"),
                attachments: Vec::new(),
            })],
        )?;
        assert_eq!(queued_ids.len(), 1);
        Ok((project_id, conv.id, ids, agy))
    }

    async fn fetch_tail(
        fixture: &TestManagerFixture,
        project_id: &ProjectId,
        conv_id: ConversationId,
        after: Option<BlockId>,
    ) -> Result<ManagerBlocksTailResponse, DeleteTestError> {
        let state = PaginationApiState {
            store: Arc::clone(&fixture.store),
            harnesses: Arc::clone(&fixture.harnesses),
            manager_runner: Arc::clone(&fixture.runner),
            manager_vms: Arc::clone(&fixture.pool),
        };
        Ok(load_conversation_tail_for_kind(
            &state,
            ConversationTailRequest {
                project_id: Some(project_id.clone()),
                kind: ConversationKind::Manager,
                conv_id,
                after_block_id: after,
            },
        )
        .await?)
    }

    fn apply_tail_delta_to_blocks(
        existing: &mut Vec<ManagerBlockDto>,
        tail: ManagerBlocksTailResponse,
    ) {
        assert!(!tail.delta.reset_required);
        if !tail.delta.removed_block_ids.is_empty() {
            let removed: HashSet<i64> = tail.delta.removed_block_ids.into_iter().collect();
            existing.retain(|b| !removed.contains(&b.id));
        }
        let mut index_by_id: HashMap<i64, usize> = existing
            .iter()
            .enumerate()
            .map(|(idx, b)| (b.id, idx))
            .collect();
        for updated in tail.delta.updated_blocks {
            if let Some(&idx) = index_by_id.get(&updated.id) {
                existing[idx] = updated;
            }
        }
        for incoming in tail.delta.blocks {
            if let Some(&idx) = index_by_id.get(&incoming.id) {
                existing[idx] = incoming;
            } else {
                let next_idx = existing.len();
                let _: Option<usize> = index_by_id.insert(incoming.id, next_idx);
                existing.push(incoming);
            }
        }
    }

    #[tokio::test]
    async fn tail_load_and_older_pages_reconstruct_full_history() -> Result<(), DeleteTestError> {
        let fixture = TestManagerFixture::new("beamshift-pagination-pages").await?;
        let (project_id, conv_id, _, agy) =
            seed_long_conversation_with_handoff(&fixture, "proj-page", 145, 75)?;

        let initial = load_conversation_response(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.harnesses,
            project_id.clone(),
            Some(conv_id.as_i64()),
        )
        .await?;

        assert!(initial.history.has_more_before);
        assert!(initial.history.oldest_loaded_block_id.is_some());
        assert!(initial.history.newest_loaded_block_id.is_some());
        assert!(initial.blocks.len() < 120);
        assert_eq!(
            initial
                .settings
                .as_ref()
                .map(|s| (&s.harness, s.model.as_str())),
            Some((&agy, "agy-beta"))
        );
        assert_eq!(initial.queued_messages.len(), 1);
        assert_eq!(initial.queued_messages[0].content, "queued follow-up");

        let mut assembled = initial.blocks.clone();
        let mut cursor = initial.history.oldest_loaded_block_id;
        let mut has_more = initial.history.has_more_before;
        let mut pages_loaded = 0_usize;
        while has_more {
            let before = cursor.ok_or(crate::manager_api::ManagerApiError::Storage)?;
            let older = load_conversation_blocks_for_kind(
                &fixture.store,
                &fixture.harnesses,
                Some(project_id.clone()),
                ConversationKind::Manager,
                conv_id,
                BlockId::new(before),
                None,
            )
            .await?;
            assert!(!older.blocks.is_empty());
            pages_loaded += 1;
            let mut next = older.blocks;
            next.extend(assembled);
            assembled = next;
            cursor = older.oldest_loaded_block_id;
            has_more = older.has_more_before;
        }
        assert!(pages_loaded >= 4);

        let full_raw = fixture.store.list_blocks(conv_id)?;
        let catalog_models = fixture.store.list_catalog_models()?;
        let expected_full = crate::manager_records::blocks_to_dtos(
            full_raw,
            &catalog_models,
            &fixture.harnesses.mcp_schema_path_prefixes(),
            false,
        );
        assert_eq!(assembled, expected_full);

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn mid_turn_model_switch_in_long_turn_never_hides_turn_or_skips_blocks()
    -> Result<(), DeleteTestError> {
        let fixture = TestManagerFixture::new("beamshift-pagination-midswitch").await?;
        let (cc, agy, _) = seed_catalog_models(&fixture)?;
        let project_id = create_test_project(&fixture.store, "proj-midswitch", &fixture.dir.path)?;

        let mut blocks = vec![NewBlock::hidden(BlockPayload::ConversationConfig {
            harness: cc.as_str().to_owned(),
            model: String::from("cc-alpha"),
            reasoning_effort: ReasoningEffort::Medium,
        })];
        for turn in 0..10 {
            blocks.push(NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: format!("early q {turn}"),
                queued_from: None,
            }));
            blocks.push(NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: format!("early a {turn}"),
                queued_from: None,
            }));
        }
        let long_turn_start_idx = blocks.len();
        blocks.push(NewBlock::visible(BlockPayload::Text {
            role: Role::User,
            content: String::from("long turn prompt"),
            queued_from: None,
        }));
        for step in 0..150 {
            if step == 40 {
                blocks.push(NewBlock::hidden(BlockPayload::ConversationConfig {
                    harness: agy.as_str().to_owned(),
                    model: String::from("agy-beta"),
                    reasoning_effort: ReasoningEffort::High,
                }));
            }
            blocks.push(NewBlock::visible(BlockPayload::Thinking {
                content: format!("step {step}"),
            }));
        }
        blocks.push(NewBlock::visible(BlockPayload::Text {
            role: Role::Assistant,
            content: String::from("final long answer"),
            queued_from: None,
        }));

        let (conv, ids) = fixture
            .store
            .create_conversation_with_settled_blocks(&project_id, &blocks)?;
        let expected_turn_start_id = ids[long_turn_start_idx].as_i64();

        let initial = load_conversation_response(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.harnesses,
            project_id.clone(),
            Some(conv.id.as_i64()),
        )
        .await?;

        assert!(initial.history.has_more_before);
        assert_eq!(
            initial.history.oldest_loaded_block_id,
            Some(expected_turn_start_id)
        );
        assert!(initial.blocks.len() > 150);
        assert!(matches!(
            initial.blocks.last().map(|b| &b.payload),
            Some(ManagerBlockPayloadDto::ModelSwitch { .. })
        ));
        assert!(initial.blocks.iter().any(|b| {
            matches!(
                &b.payload,
                ManagerBlockPayloadDto::Text {
                    role: ManagerRole::Assistant,
                    content,
                    ..
                } if content == "final long answer"
            )
        }));

        let older = load_conversation_blocks_for_kind(
            &fixture.store,
            &fixture.harnesses,
            Some(project_id.clone()),
            ConversationKind::Manager,
            conv.id,
            BlockId::new(expected_turn_start_id),
            None,
        )
        .await?;
        assert!(!older.has_more_before);
        let mut assembled = older.blocks;
        assembled.extend(initial.blocks);

        let full_raw = fixture.store.list_blocks(conv.id)?;
        let catalog_models = fixture.store.list_catalog_models()?;
        let expected_full = crate::manager_records::blocks_to_dtos(
            full_raw,
            &catalog_models,
            &fixture.harnesses.mcp_schema_path_prefixes(),
            false,
        );
        assert_eq!(assembled, expected_full);

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn explicit_limit_500_scales_past_20_turns_on_short_turn_chat()
    -> Result<(), DeleteTestError> {
        let fixture = TestManagerFixture::new("beamshift-pagination-limit500").await?;
        let (project_id, conv_id, _, _) =
            seed_long_conversation_with_handoff(&fixture, "proj-limit500", 75, 1000)?;

        let initial = load_conversation_response(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.harnesses,
            project_id.clone(),
            Some(conv_id.as_i64()),
        )
        .await?;
        let before = initial
            .history
            .oldest_loaded_block_id
            .ok_or(crate::manager_api::ManagerApiError::Storage)?;

        let older = load_conversation_blocks_for_kind(
            &fixture.store,
            &fixture.harnesses,
            Some(project_id.clone()),
            ConversationKind::Manager,
            conv_id,
            BlockId::new(before),
            Some(500),
        )
        .await?;
        assert!(!older.has_more_before);
        assert!(older.blocks.len() >= 100);

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn tool_call_and_result_never_split_when_call_lies_outside_initial_raw_window()
    -> Result<(), DeleteTestError> {
        let fixture = TestManagerFixture::new("beamshift-pagination-toolpair").await?;
        let (cc, _, _) = seed_catalog_models(&fixture)?;
        let project_id = create_test_project(&fixture.store, "proj-toolpair", &fixture.dir.path)?;

        let mut blocks = vec![
            NewBlock::hidden(BlockPayload::ConversationConfig {
                harness: cc.as_str().to_owned(),
                model: String::from("cc-alpha"),
                reasoning_effort: ReasoningEffort::Medium,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("start wide tool call"),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::ToolCall {
                call_id: String::from("call-wide"),
                name: String::from("read_file"),
                input: String::from(r#"{"Path":"/project/Cargo.toml"}"#),
                interactive: false,
            }),
        ];
        let (conv, head_ids) = fixture
            .store
            .create_conversation_with_settled_blocks(&project_id, &blocks)?;
        let call_block_id = head_ids[2];

        blocks.clear();
        for idx in 0..135 {
            blocks.push(NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: format!("interleaved steer {idx}"),
                queued_from: None,
            }));
            blocks.push(NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: format!("interleaved note {idx}"),
                queued_from: None,
            }));
        }
        blocks.push(NewBlock::visible(BlockPayload::ToolResult {
            call_id: String::from("call-wide"),
            source_block_id: call_block_id.into(),
            content: String::from("ok"),
            render_version: RenderVersion::new(1),
        }));
        blocks.push(NewBlock::visible(BlockPayload::Text {
            role: Role::Assistant,
            content: String::from("wide tool completed"),
            queued_from: None,
        }));
        let tail_ids = fixture.store.append_blocks(conv.id, &blocks)?;
        let result_block_id = tail_ids[tail_ids.len() - 2];
        assert_eq!(
            fixture.store.advance_cursor(
                conv.id,
                *tail_ids
                    .last()
                    .ok_or(crate::manager_api::ManagerApiError::Storage)?
            )?,
            beamshift_core::ledger::CursorAdvance::Advanced
        );

        let initial = load_conversation_response(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.harnesses,
            project_id.clone(),
            Some(conv.id.as_i64()),
        )
        .await?;

        assert!(
            initial
                .blocks
                .iter()
                .any(|b| b.id == call_block_id.as_i64())
        );
        assert!(
            initial
                .blocks
                .iter()
                .any(|b| b.id == result_block_id.as_i64())
        );

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn incremental_tail_updates_tool_call_enrichment_live() -> Result<(), DeleteTestError> {
        let fixture = TestManagerFixture::new("beamshift-pagination-tail-enrich").await?;
        let (cc, _, _) = seed_catalog_models(&fixture)?;
        let project_id =
            create_test_project(&fixture.store, "proj-tail-enrich", &fixture.dir.path)?;
        let (conv, base_ids) = fixture.store.create_conversation_with_settled_blocks(
            &project_id,
            &[
                NewBlock::hidden(BlockPayload::ConversationConfig {
                    harness: cc.as_str().to_owned(),
                    model: String::from("cc-alpha"),
                    reasoning_effort: ReasoningEffort::Medium,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("create board task"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::ToolCall {
                    call_id: String::from("call-board"),
                    name: String::from("call_mcp_tool"),
                    input: json!({
                        "ServerName": "beamshift_beamshift",
                        "ToolName": "board_create_task",
                        "Arguments": {
                            "title": "Fix live enrichment",
                            "status": "in_review"
                        }
                    })
                    .to_string(),
                    interactive: false,
                }),
            ],
        )?;
        let call_id = base_ids[2];

        let initial = load_conversation_response(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.harnesses,
            project_id.clone(),
            Some(conv.id.as_i64()),
        )
        .await?;
        let mut live_blocks = initial.blocks.clone();
        assert!(matches!(
            &live_blocks[1].payload,
            ManagerBlockPayloadDto::ToolCall { presentation, .. }
                if presentation.task_id.is_none()
        ));

        let res_ids = fixture.store.append_blocks(
            conv.id,
            &[NewBlock::visible(BlockPayload::ToolResult {
                call_id: String::from("call-board"),
                source_block_id: call_id.into(),
                content: json!({
                    "id": 125,
                    "title": "Fix live enrichment",
                    "status": "in_review"
                })
                .to_string(),
                render_version: RenderVersion::new(1),
            })],
        )?;
        assert_eq!(
            fixture.store.advance_cursor(conv.id, res_ids[0])?,
            beamshift_core::ledger::CursorAdvance::Advanced
        );

        let tail_res = fetch_tail(&fixture, &project_id, conv.id, Some(call_id)).await?;
        assert!(!tail_res.delta.reset_required);
        assert_eq!(tail_res.delta.updated_blocks.len(), 1);
        assert!(matches!(
            &tail_res.delta.updated_blocks[0].payload,
            ManagerBlockPayloadDto::ToolCall { presentation, .. }
                if presentation.label == "Created #125" && presentation.task_id == Some(125)
        ));
        apply_tail_delta_to_blocks(&mut live_blocks, tail_res);

        let full_raw = fixture.store.list_blocks(conv.id)?;
        let catalog_models = fixture.store.list_catalog_models()?;
        let expected_full = crate::manager_records::blocks_to_dtos(
            full_raw,
            &catalog_models,
            &fixture.harnesses.mcp_schema_path_prefixes(),
            false,
        );
        assert_eq!(live_blocks, expected_full);

        fixture.finish().await;
        Ok(())
    }

    fn assert_matches_full_projection(
        fixture: &TestManagerFixture,
        conv_id: ConversationId,
        actual: &[ManagerBlockDto],
    ) -> Result<(), DeleteTestError> {
        let full_raw = fixture.store.list_blocks(conv_id)?;
        let catalog_models = fixture.store.list_catalog_models()?;
        let expected_full = crate::manager_records::blocks_to_dtos(
            full_raw,
            &catalog_models,
            &fixture.harnesses.mcp_schema_path_prefixes(),
            false,
        );
        assert_eq!(actual, expected_full);
        Ok(())
    }

    fn append_config(
        fixture: &TestManagerFixture,
        conv_id: ConversationId,
        harness: &HarnessId,
        model: &str,
        reasoning_effort: ReasoningEffort,
    ) -> Result<BlockId, DeleteTestError> {
        let ids = fixture.store.append_blocks(
            conv_id,
            &[NewBlock::hidden(BlockPayload::ConversationConfig {
                harness: harness.as_str().to_owned(),
                model: model.to_owned(),
                reasoning_effort,
            })],
        )?;
        Ok(ids[0])
    }

    #[tokio::test]
    async fn incremental_tail_handles_idle_switches_and_late_handoff_without_reset()
    -> Result<(), DeleteTestError> {
        let fixture = TestManagerFixture::new("beamshift-pagination-tail-switch").await?;
        let (cc, agy, pi) = seed_catalog_models(&fixture)?;
        let project_id =
            create_test_project(&fixture.store, "proj-tail-switch", &fixture.dir.path)?;
        let (conv, base_ids) = fixture.store.create_conversation_with_settled_blocks(
            &project_id,
            &[
                NewBlock::hidden(BlockPayload::ConversationConfig {
                    harness: cc.as_str().to_owned(),
                    model: String::from("cc-alpha"),
                    reasoning_effort: ReasoningEffort::Medium,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("initial"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("done"),
                    queued_from: None,
                }),
            ],
        )?;
        let initial = load_conversation_response(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.harnesses,
            project_id.clone(),
            Some(conv.id.as_i64()),
        )
        .await?;
        let mut live_blocks = initial.blocks.clone();

        let cfg1 = append_config(&fixture, conv.id, &agy, "agy-beta", ReasoningEffort::Medium)?;
        let tail_cfg1 = fetch_tail(&fixture, &project_id, conv.id, Some(base_ids[2])).await?;
        assert!(!tail_cfg1.delta.reset_required && tail_cfg1.delta.removed_block_ids.is_empty());
        assert_eq!(tail_cfg1.delta.blocks.len(), 1);
        apply_tail_delta_to_blocks(&mut live_blocks, tail_cfg1);

        let cfg2 = append_config(&fixture, conv.id, &pi, "pi-gamma", ReasoningEffort::High)?;
        let tail_cfg2 = fetch_tail(&fixture, &project_id, conv.id, Some(cfg1)).await?;
        assert!(!tail_cfg2.delta.reset_required);
        assert_eq!(tail_cfg2.delta.removed_block_ids, vec![cfg1.as_i64()]);
        assert_eq!(tail_cfg2.delta.blocks.len(), 1);
        assert_eq!(tail_cfg2.delta.blocks[0].id, cfg2.as_i64());
        apply_tail_delta_to_blocks(&mut live_blocks, tail_cfg2);

        let user_next = fixture.store.append_blocks(
            conv.id,
            &[NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("continue on gamma"),
                queued_from: None,
            })],
        )?;
        let tail_user = fetch_tail(&fixture, &project_id, conv.id, Some(cfg2)).await?;
        assert!(!tail_user.delta.reset_required);
        apply_tail_delta_to_blocks(&mut live_blocks, tail_user);

        let handoff_ids = fixture.store.append_blocks(
            conv.id,
            &[
                NewBlock::visible(BlockPayload::Status {
                    kind: StatusKind::Compacted {
                        cause: CompactionCause::Handoff {
                            from_harness: cc.clone(),
                        },
                    },
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("gamma reply"),
                    queued_from: None,
                }),
            ],
        )?;
        assert_eq!(
            fixture.store.advance_cursor(conv.id, handoff_ids[1])?,
            beamshift_core::ledger::CursorAdvance::Advanced
        );
        let tail_handoff = fetch_tail(&fixture, &project_id, conv.id, Some(user_next[0])).await?;
        assert!(!tail_handoff.delta.reset_required);
        assert_eq!(tail_handoff.delta.updated_blocks.len(), 1);
        assert!(matches!(
            &tail_handoff.delta.updated_blocks[0].payload,
            ManagerBlockPayloadDto::ModelSwitch {
                compacted: true,
                ..
            }
        ));
        assert_eq!(tail_handoff.delta.blocks.len(), 1);
        apply_tail_delta_to_blocks(&mut live_blocks, tail_handoff);
        assert_matches_full_projection(&fixture, conv.id, &live_blocks)?;

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn model_switch_and_turn_retry_order_matches_live_tail_and_full_reload()
    -> Result<(), DeleteTestError> {
        let fixture = TestManagerFixture::new("beamshift-pagination-retry-order").await?;
        let (cc, agy, _) = seed_catalog_models(&fixture)?;
        let project_id = create_test_project(&fixture.store, "proj-retry", &fixture.dir.path)?;

        let (conv, base_ids) = fixture.store.create_conversation_with_settled_blocks(
            &project_id,
            &[
                NewBlock::hidden(BlockPayload::ConversationConfig {
                    harness: cc.as_str().to_owned(),
                    model: String::from("cc-alpha"),
                    reasoning_effort: ReasoningEffort::Medium,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("do risky thing"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::TurnError {
                    message: String::from("upstream failed"),
                }),
            ],
        )?;
        let err_id = base_ids[2];

        let initial = load_conversation_response(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.harnesses,
            project_id.clone(),
            Some(conv.id.as_i64()),
        )
        .await?;
        let mut live_blocks = initial.blocks.clone();

        let cfg_ids = fixture.store.append_blocks(
            conv.id,
            &[NewBlock::hidden(BlockPayload::ConversationConfig {
                harness: agy.as_str().to_owned(),
                model: String::from("agy-beta"),
                reasoning_effort: ReasoningEffort::High,
            })],
        )?;
        let tail_switch = fetch_tail(&fixture, &project_id, conv.id, Some(err_id)).await?;
        apply_tail_delta_to_blocks(&mut live_blocks, tail_switch);

        let retry_ids = fixture.store.append_blocks(
            conv.id,
            &[
                NewBlock::hidden(BlockPayload::TurnRetry {
                    for_error_block_id: err_id.into(),
                }),
                NewBlock::visible(BlockPayload::Status {
                    kind: StatusKind::Compacted {
                        cause: CompactionCause::Handoff {
                            from_harness: cc.clone(),
                        },
                    },
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("recovered on beta"),
                    queued_from: None,
                }),
            ],
        )?;
        assert_eq!(
            fixture.store.advance_cursor(conv.id, retry_ids[2])?,
            beamshift_core::ledger::CursorAdvance::Advanced
        );
        let tail_retry = fetch_tail(&fixture, &project_id, conv.id, Some(cfg_ids[0])).await?;
        apply_tail_delta_to_blocks(&mut live_blocks, tail_retry);

        let reloaded = load_conversation_response(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.harnesses,
            project_id.clone(),
            Some(conv.id.as_i64()),
        )
        .await?;
        assert_eq!(live_blocks, reloaded.blocks);
        assert_eq!(live_blocks.len(), 4);
        assert!(matches!(
            live_blocks[2].payload,
            ManagerBlockPayloadDto::ModelSwitch {
                compacted: true,
                ..
            }
        ));
        assert!(matches!(
            &live_blocks[3].payload,
            ManagerBlockPayloadDto::Text {
                role: ManagerRole::Assistant,
                content,
                ..
            } if content == "recovered on beta"
        ));

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn incremental_tail_tracks_updates_recovery_stale_cursor_and_overflow_bound()
    -> Result<(), DeleteTestError> {
        let fixture = TestManagerFixture::new("beamshift-pagination-tail").await?;
        let (project_id, conv_id, ids, _) =
            seed_long_conversation_with_handoff(&fixture, "proj-tail", 35, 20)?;

        let initial = load_conversation_response(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.harnesses,
            project_id.clone(),
            Some(conv_id.as_i64()),
        )
        .await?;
        let anchor = initial
            .history
            .newest_loaded_block_id
            .ok_or(crate::manager_api::ManagerApiError::Storage)?;

        let new_ids = fixture.store.append_blocks(
            conv_id,
            &[
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("incremental turn"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::ToolCall {
                    call_id: String::from("call-inc"),
                    name: String::from("read_file"),
                    input: String::from(r#"{"Path":"/project/Cargo.toml"}"#),
                    interactive: false,
                }),
            ],
        )?;
        assert_eq!(
            fixture.store.advance_cursor(conv_id, new_ids[1])?,
            beamshift_core::ledger::CursorAdvance::Advanced
        );

        let tail_1 = fetch_tail(&fixture, &project_id, conv_id, Some(BlockId::new(anchor))).await?;
        assert!(!tail_1.delta.reset_required);
        assert_eq!(tail_1.delta.blocks.len(), 2);
        assert_eq!(
            tail_1.delta.newest_loaded_block_id,
            Some(new_ids[1].as_i64())
        );
        assert!(tail_1.delta.blocks.iter().any(|b| {
            matches!(
                &b.payload,
                ManagerBlockPayloadDto::Text {
                    role: ManagerRole::User,
                    content,
                    ..
                } if content == "incremental turn"
            )
        }));

        let res_ids = fixture.store.append_blocks(
            conv_id,
            &[
                NewBlock::visible(BlockPayload::ToolResult {
                    call_id: String::from("call-inc"),
                    source_block_id: new_ids[1].into(),
                    content: String::from("ok"),
                    render_version: RenderVersion::new(1),
                }),
                NewBlock::visible(BlockPayload::TurnError {
                    message: String::from("upstream 503"),
                }),
            ],
        )?;
        assert_eq!(
            fixture.store.advance_cursor(conv_id, res_ids[1])?,
            beamshift_core::ledger::CursorAdvance::Advanced
        );

        let tail_2 = fetch_tail(&fixture, &project_id, conv_id, Some(new_ids[1])).await?;
        assert!(!tail_2.delta.reset_required);
        assert_eq!(tail_2.delta.blocks.len(), 2);
        assert_eq!(
            tail_2.recovery,
            Some(ManagerTurnRecoveryDto {
                target_block_id: res_ids[1].as_i64(),
                kind: ManagerRecoveryTargetKind::TurnError,
                can_resume: false,
            })
        );

        let stale_tail = fetch_tail(
            &fixture,
            &project_id,
            conv_id,
            Some(BlockId::new(ids[0].as_i64() + 999_999)),
        )
        .await?;
        assert!(stale_tail.delta.reset_required);
        assert!(stale_tail.delta.blocks.is_empty());

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn incremental_tail_triggers_reset_when_delta_exceeds_bound()
    -> Result<(), DeleteTestError> {
        let fixture = TestManagerFixture::new("beamshift-pagination-tail-bound").await?;
        let (project_id, conv_id, ids, _) =
            seed_long_conversation_with_handoff(&fixture, "proj-tail-bound", 5, 100)?;
        let anchor = *ids
            .last()
            .ok_or(crate::manager_api::ManagerApiError::Storage)?;

        let flood: Vec<NewBlock> = (0..=MAX_TAIL_DELTA_BLOCKS)
            .map(|idx| {
                NewBlock::visible(BlockPayload::Text {
                    role: Role::Assistant,
                    content: format!("flood {idx}"),
                    queued_from: None,
                })
            })
            .collect();
        let flood_ids = fixture.store.append_blocks(conv_id, &flood)?;
        let overflow_tail = fetch_tail(&fixture, &project_id, conv_id, Some(anchor)).await?;
        assert!(overflow_tail.delta.reset_required);
        assert!(overflow_tail.delta.blocks.is_empty());
        assert_eq!(
            overflow_tail.delta.newest_loaded_block_id,
            flood_ids.last().map(|id| id.as_i64())
        );

        fixture.finish().await;
        Ok(())
    }
}
