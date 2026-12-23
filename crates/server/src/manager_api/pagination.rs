// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::sync::Arc;

use axum::extract::{FromRef, Path, Query, State};
use axum::routing::get;
use axum::{Json, Router};
use beamshift_contracts::{
    ManagerBlockDto, ManagerBlocksPageResponse, ManagerBlocksTailResponse, oldest_cursor_block_id,
    slice_before_cursor_on_turn_boundary, slice_tail_on_turn_boundary, turn_boundary_indices,
};
use beamshift_core::access::Permission;
use beamshift_core::ledger::{
    BlockId, BlockPayload, CompactionCause, ConversationId, ConversationKind, LedgerStore,
    ModelSwitchSeed, Role, StatusKind,
};
use beamshift_core::manager_catalog::{CatalogModel, ManagerCatalogStore};
use beamshift_core::project::ProjectId;
use beamshift_ledger::agency::queued_state;
use beamshift_store::SqliteStore;
use serde::Deserialize;

use crate::auth::AuthenticatedSession;
use crate::harness_policy::HarnessPolicy;
use crate::manager_records::{
    blocks_to_dtos_with_context, config_to_dto, queued_record_to_dto,
    stored_config_to_conversation_config, streaming_tail_to_dto,
};
use crate::manager_runner::ManagerRunner;
use crate::manager_vm::ManagerVmPool;
use crate::routes::ServerContext;
use crate::subagent_api::load_conversation_subagent_dtos;

use super::recover::derive_conversation_recovery;
use super::{
    ManagerApiError, build_project_conversation_dtos, ensure_project_exists,
    load_project_conversation_by_kind, resolve_available_commands_for_harness, run_storage,
};

pub(super) const DEFAULT_PAGE_TARGET_TURNS: usize = 20;
pub(super) const DEFAULT_PAGE_TARGET_BLOCKS: usize = 120;
const MAX_PAGE_TARGET_BLOCKS: usize = 500;
const MIN_RAW_FETCH_LIMIT: usize = 64;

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
}

#[derive(Default)]
pub(super) struct PagedTailDtos {
    pub blocks: Vec<ManagerBlockDto>,
    pub has_more_before: bool,
    pub oldest_loaded_block_id: Option<i64>,
    pub newest_loaded_block_id: Option<i64>,
}

pub(super) struct OlderPageDtos {
    pub blocks: Vec<ManagerBlockDto>,
    pub has_more_before: bool,
    pub oldest_loaded_block_id: Option<i64>,
}

pub(super) struct IncrementalTailDtos {
    pub reset_required: bool,
    pub blocks: Vec<ManagerBlockDto>,
    pub newest_loaded_block_id: Option<i64>,
}

pub(super) fn load_turn_aligned_tail_dtos(
    store: &SqliteStore,
    conv_id: ConversationId,
    catalog_models: &[CatalogModel],
    mcp_schema_prefixes: &[&str],
    is_running: bool,
    target_turns: usize,
    target_blocks: usize,
) -> Result<PagedTailDtos, ManagerApiError> {
    let mut raw_limit = target_blocks.saturating_mul(2).max(MIN_RAW_FETCH_LIMIT);
    loop {
        let page = store
            .list_blocks_tail(conv_id, raw_limit)
            .map_err(|err| ManagerApiError::from_store(&err))?;
        if page.blocks.is_empty() {
            return Ok(PagedTailDtos {
                blocks: Vec::new(),
                has_more_before: false,
                oldest_loaded_block_id: None,
                newest_loaded_block_id: None,
            });
        }
        let seed = if page.has_more_before {
            store
                .model_switch_seed_before(conv_id, page.oldest_block_id)
                .map_err(|err| ManagerApiError::from_store(&err))?
        } else {
            ModelSwitchSeed::default()
        };
        let dtos = blocks_to_dtos_with_context(
            page.blocks,
            &[],
            &seed,
            catalog_models,
            mcp_schema_prefixes,
            !is_running,
        );
        let boundaries = turn_boundary_indices(&dtos);
        if page.has_more_before && boundaries.len() <= 1 {
            raw_limit = raw_limit.saturating_mul(2);
            continue;
        }
        let safe_start = if page.has_more_before {
            boundaries[1]
        } else {
            0
        };
        let safe_turns = if page.has_more_before {
            boundaries.len().saturating_sub(1)
        } else {
            boundaries.len()
        };
        let safe_blocks = dtos.len().saturating_sub(safe_start);
        if page.has_more_before && safe_turns < target_turns && safe_blocks < target_blocks {
            raw_limit = raw_limit.saturating_mul(2);
            continue;
        }
        let slice = slice_tail_on_turn_boundary(&dtos[safe_start..], target_turns, target_blocks);
        let final_dtos = slice.blocks.to_vec();
        let oldest_loaded_block_id = oldest_cursor_block_id(&final_dtos);
        let has_more_before = match oldest_loaded_block_id {
            Some(oldest) => store
                .has_visible_blocks_before(conv_id, BlockId::new(oldest))
                .map_err(|err| ManagerApiError::from_store(&err))?,
            None => false,
        };
        return Ok(PagedTailDtos {
            blocks: final_dtos,
            has_more_before,
            oldest_loaded_block_id,
            newest_loaded_block_id: page.newest_block_id.map(BlockId::as_i64),
        });
    }
}

pub(super) fn load_turn_aligned_older_dtos(
    store: &SqliteStore,
    conv_id: ConversationId,
    before_block_id: BlockId,
    catalog_models: &[CatalogModel],
    mcp_schema_prefixes: &[&str],
    target_turns: usize,
    target_blocks: usize,
) -> Result<OlderPageDtos, ManagerApiError> {
    let mut raw_limit = target_blocks.saturating_mul(2).max(MIN_RAW_FETCH_LIMIT);
    loop {
        let page = store
            .list_blocks_before(conv_id, before_block_id, raw_limit)
            .map_err(|err| ManagerApiError::from_store(&err))?;
        if page.blocks.is_empty() {
            return Ok(OlderPageDtos {
                blocks: Vec::new(),
                has_more_before: false,
                oldest_loaded_block_id: None,
            });
        }
        let seed = if page.has_more_before {
            store
                .model_switch_seed_before(conv_id, page.oldest_block_id)
                .map_err(|err| ManagerApiError::from_store(&err))?
        } else {
            ModelSwitchSeed::default()
        };
        let dtos = blocks_to_dtos_with_context(
            page.blocks,
            &[],
            &seed,
            catalog_models,
            mcp_schema_prefixes,
            false,
        );
        let boundaries = turn_boundary_indices(&dtos);
        if page.has_more_before && boundaries.len() <= 1 {
            raw_limit = raw_limit.saturating_mul(2);
            continue;
        }
        let safe_start = if page.has_more_before {
            boundaries[1]
        } else {
            0
        };
        let safe_turns = if page.has_more_before {
            boundaries.len().saturating_sub(1)
        } else {
            boundaries.len()
        };
        let safe_blocks = dtos.len().saturating_sub(safe_start);
        if page.has_more_before && safe_turns < target_turns && safe_blocks < target_blocks {
            raw_limit = raw_limit.saturating_mul(2);
            continue;
        }
        let slice = slice_before_cursor_on_turn_boundary(
            &dtos[safe_start..],
            before_block_id.as_i64(),
            target_turns,
            target_blocks,
        );
        let final_dtos = slice.blocks.to_vec();
        let oldest_loaded_block_id = oldest_cursor_block_id(&final_dtos);
        let has_more_before = match oldest_loaded_block_id {
            Some(oldest) => store
                .has_visible_blocks_before(conv_id, BlockId::new(oldest))
                .map_err(|err| ManagerApiError::from_store(&err))?,
            None => false,
        };
        return Ok(OlderPageDtos {
            blocks: final_dtos,
            has_more_before,
            oldest_loaded_block_id,
        });
    }
}

const fn is_raw_turn_trigger(payload: &BlockPayload) -> bool {
    matches!(
        payload,
        BlockPayload::Text {
            role: Role::User,
            ..
        } | BlockPayload::Attachment {
            role: Role::User,
            ..
        } | BlockPayload::ScheduledWake { .. }
            | BlockPayload::BoardNotification { .. }
            | BlockPayload::SubagentNotification { .. }
            | BlockPayload::SlashCommand { .. }
    )
}

pub(super) fn load_incremental_tail_dtos(
    store: &SqliteStore,
    conv_id: ConversationId,
    after_block_id: Option<BlockId>,
    catalog_models: &[CatalogModel],
    mcp_schema_prefixes: &[&str],
    is_running: bool,
) -> Result<IncrementalTailDtos, ManagerApiError> {
    let Some(anchor) = after_block_id else {
        let latest = store
            .latest_conversation_block_id(conv_id)
            .map_err(|err| ManagerApiError::from_store(&err))?;
        return Ok(IncrementalTailDtos {
            reset_required: latest.is_some(),
            blocks: Vec::new(),
            newest_loaded_block_id: latest.map(BlockId::as_i64),
        });
    };

    let page = store
        .list_blocks_after(conv_id, anchor)
        .map_err(|err| ManagerApiError::from_store(&err))?;
    if !page.anchor_present {
        return Ok(IncrementalTailDtos {
            reset_required: true,
            blocks: Vec::new(),
            newest_loaded_block_id: page.newest_block_id.map(BlockId::as_i64),
        });
    }

    let seed = store
        .model_switch_seed_before(conv_id, page.blocks.first().map(|b| b.id))
        .map_err(|err| ManagerApiError::from_store(&err))?;

    let mut saw_trigger = false;
    let mut needs_handoff_reset = false;
    let mut config_before_trigger = false;
    for block in &page.blocks {
        if block.frontend_visible && is_raw_turn_trigger(&block.payload) {
            saw_trigger = true;
            continue;
        }
        if !saw_trigger {
            if matches!(block.payload, BlockPayload::ConversationConfig { .. }) {
                config_before_trigger = true;
            }
            if block.frontend_visible
                && matches!(
                    block.payload,
                    BlockPayload::Status {
                        kind: StatusKind::Compacted {
                            cause: CompactionCause::Handoff { .. }
                        }
                    }
                )
            {
                needs_handoff_reset = true;
            }
        }
    }

    if needs_handoff_reset || (seed.pending.is_some() && config_before_trigger) {
        return Ok(IncrementalTailDtos {
            reset_required: true,
            blocks: Vec::new(),
            newest_loaded_block_id: page.newest_block_id.map(BlockId::as_i64),
        });
    }

    let present_ids: HashSet<BlockId> = page.blocks.iter().map(|b| b.id).collect();
    let missing_tool_calls: Vec<BlockId> = page
        .blocks
        .iter()
        .filter_map(|block| match &block.payload {
            BlockPayload::ToolResult {
                source_block_id, ..
            } if !present_ids.contains(source_block_id) => Some(*source_block_id),
            _ => None,
        })
        .collect();
    let extra_tool_calls = if missing_tool_calls.is_empty() {
        Vec::new()
    } else {
        store
            .list_blocks_by_ids(conv_id, &missing_tool_calls)
            .map_err(|err| ManagerApiError::from_store(&err))?
    };

    let dtos = blocks_to_dtos_with_context(
        page.blocks,
        &extra_tool_calls,
        &seed,
        catalog_models,
        mcp_schema_prefixes,
        !is_running,
    );

    Ok(IncrementalTailDtos {
        reset_required: false,
        blocks: dtos,
        newest_loaded_block_id: page.newest_block_id.map(BlockId::as_i64),
    })
}

async fn get_conversation_blocks(
    session: AuthenticatedSession,
    State(state): State<PaginationApiState>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
    Query(query): Query<ConversationBlocksQuery>,
) -> Result<Json<ManagerBlocksPageResponse>, ManagerApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectManagerRead, &pid)
        .map_err(ManagerApiError::Auth)?;
    let response = load_conversation_blocks_for_kind(
        &state.store,
        &state.harnesses,
        pid,
        ConversationKind::Manager,
        ConversationId::new(raw_conv_id),
        BlockId::new(query.before_block_id),
        query.limit,
    )
    .await?;
    Ok(Json(response))
}

async fn get_session_conversation_blocks(
    session: AuthenticatedSession,
    State(state): State<PaginationApiState>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
    Query(query): Query<ConversationBlocksQuery>,
) -> Result<Json<ManagerBlocksPageResponse>, ManagerApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectVmRead, &pid)
        .map_err(ManagerApiError::Auth)?;
    let response = load_conversation_blocks_for_kind(
        &state.store,
        &state.harnesses,
        pid,
        ConversationKind::Coding,
        ConversationId::new(raw_conv_id),
        BlockId::new(query.before_block_id),
        query.limit,
    )
    .await?;
    Ok(Json(response))
}

async fn get_conversation_tail(
    session: AuthenticatedSession,
    State(state): State<PaginationApiState>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
    Query(query): Query<ConversationTailQuery>,
) -> Result<Json<ManagerBlocksTailResponse>, ManagerApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectManagerRead, &pid)
        .map_err(ManagerApiError::Auth)?;
    let response = load_conversation_tail_for_kind(
        &state.store,
        &state.manager_runner,
        &state.manager_vms,
        &state.harnesses,
        pid,
        ConversationKind::Manager,
        ConversationId::new(raw_conv_id),
        query.after_block_id.map(BlockId::new),
    )
    .await?;
    Ok(Json(response))
}

async fn get_session_conversation_tail(
    session: AuthenticatedSession,
    State(state): State<PaginationApiState>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
    Query(query): Query<ConversationTailQuery>,
) -> Result<Json<ManagerBlocksTailResponse>, ManagerApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectVmRead, &pid)
        .map_err(ManagerApiError::Auth)?;
    let response = load_conversation_tail_for_kind(
        &state.store,
        &state.manager_runner,
        &state.manager_vms,
        &state.harnesses,
        pid,
        ConversationKind::Coding,
        ConversationId::new(raw_conv_id),
        query.after_block_id.map(BlockId::new),
    )
    .await?;
    Ok(Json(response))
}

pub(crate) async fn load_conversation_blocks_for_kind(
    store: &Arc<SqliteStore>,
    harnesses: &Arc<HarnessPolicy>,
    project_id: ProjectId,
    kind: ConversationKind,
    conv_id: ConversationId,
    before_block_id: BlockId,
    requested_limit: Option<usize>,
) -> Result<ManagerBlocksPageResponse, ManagerApiError> {
    let harnesses = Arc::clone(harnesses);
    run_storage(store, move |store| {
        ensure_project_exists(store, &project_id)?;
        let conv = load_project_conversation_by_kind(store, &project_id, kind, conv_id)?;
        let catalog_models = store
            .list_catalog_models()
            .map_err(|err| ManagerApiError::from_store(&err))?;
        let mcp_schema_prefixes = harnesses.mcp_schema_path_prefixes();
        let target_blocks = requested_limit
            .unwrap_or(DEFAULT_PAGE_TARGET_BLOCKS)
            .clamp(1, MAX_PAGE_TARGET_BLOCKS);
        let target_turns = DEFAULT_PAGE_TARGET_TURNS.min(target_blocks);
        let page = load_turn_aligned_older_dtos(
            store,
            conv.id,
            before_block_id,
            &catalog_models,
            &mcp_schema_prefixes,
            target_turns,
            target_blocks,
        )?;
        Ok(ManagerBlocksPageResponse {
            conversation_id: conv.id.as_i64(),
            blocks: page.blocks,
            has_more_before: page.has_more_before,
            oldest_loaded_block_id: page.oldest_loaded_block_id,
        })
    })
    .await
}

#[expect(clippy::too_many_arguments)]
pub(crate) async fn load_conversation_tail_for_kind(
    store: &Arc<SqliteStore>,
    manager_runner: &Arc<ManagerRunner>,
    manager_vms: &Arc<ManagerVmPool>,
    harnesses: &Arc<HarnessPolicy>,
    project_id: ProjectId,
    kind: ConversationKind,
    conv_id: ConversationId,
    after_block_id: Option<BlockId>,
) -> Result<ManagerBlocksTailResponse, ManagerApiError> {
    let manager_runner = Arc::clone(manager_runner);
    let harnesses = Arc::clone(harnesses);
    let mut response = run_storage(store, move |store| {
        load_conversation_tail_sync(
            store,
            &manager_runner,
            &harnesses,
            &project_id,
            kind,
            conv_id,
            after_block_id,
        )
    })
    .await?;
    response.owning_vm = manager_vms.owning_vm(conv_id).await;
    Ok(response)
}

fn load_conversation_tail_sync(
    store: &SqliteStore,
    manager_runner: &ManagerRunner,
    harnesses: &HarnessPolicy,
    project_id: &ProjectId,
    kind: ConversationKind,
    conv_id: ConversationId,
    after_block_id: Option<BlockId>,
) -> Result<ManagerBlocksTailResponse, ManagerApiError> {
    ensure_project_exists(store, project_id)?;
    let conv = load_project_conversation_by_kind(store, project_id, kind, conv_id)?;

    let raw_tails = store
        .list_streaming_tails(conv.id)
        .map_err(|err| ManagerApiError::from_store(&err))?;
    let is_running = !raw_tails.is_empty() || manager_runner.is_turn_running(conv.id);
    let has_background_work = manager_runner.has_background_work(conv.id);
    let run_status = if is_running {
        manager_runner.run_status(conv.id)
    } else {
        None
    };
    let settings = store
        .latest_conversation_config(conv.id)
        .map_err(|err| ManagerApiError::from_store(&err))?
        .and_then(stored_config_to_conversation_config)
        .map(config_to_dto);
    let agency_blocks = store
        .list_agency_tail_blocks(conv.id)
        .map_err(|err| ManagerApiError::from_store(&err))?;
    let recovery = derive_conversation_recovery(
        store,
        &conv,
        &agency_blocks,
        settings.as_ref(),
        !raw_tails.is_empty() || manager_runner.has_active_or_pending_turn(conv.id),
    )?;
    let queued = queued_state(&conv, &agency_blocks);
    let queued_messages = queued.records().iter().map(queued_record_to_dto).collect();
    let queued_parked_by_stop = queued.is_parked_by_stop();
    let catalog_models = store
        .list_catalog_models()
        .map_err(|err| ManagerApiError::from_store(&err))?;
    let mcp_schema_prefixes = harnesses.mcp_schema_path_prefixes();
    let tail = load_incremental_tail_dtos(
        store,
        conv.id,
        after_block_id,
        &catalog_models,
        &mcp_schema_prefixes,
        is_running,
    )?;
    let streaming_tails = raw_tails
        .into_iter()
        .map(|item| streaming_tail_to_dto(item, &mcp_schema_prefixes))
        .collect();
    let subagents =
        load_conversation_subagent_dtos(store, project_id, conv.id, &mcp_schema_prefixes)?;
    let latest_project_settings = store
        .latest_project_conversation_config_by_kind(project_id, kind)
        .map_err(|err| ManagerApiError::from_store(&err))?
        .and_then(stored_config_to_conversation_config)
        .map(config_to_dto);
    let available_commands = match settings
        .as_ref()
        .or(latest_project_settings.as_ref())
        .map(|cfg| &cfg.harness)
    {
        Some(harness) => resolve_available_commands_for_harness(
            store,
            manager_runner,
            harnesses,
            Some(conv.id),
            harness,
        )?,
        None => Vec::new(),
    };
    let (conversations, active_conversation) = build_project_conversation_dtos(
        store,
        manager_runner,
        harnesses,
        project_id,
        kind,
        Some(conv.id),
        is_running || has_background_work,
    )?;

    Ok(ManagerBlocksTailResponse {
        conversation_id: conv.id.as_i64(),
        reset_required: tail.reset_required,
        blocks: tail.blocks,
        newest_loaded_block_id: tail.newest_loaded_block_id,
        conversations,
        active_conversation,
        streaming_tails,
        queued_messages,
        queued_parked_by_stop,
        settings,
        latest_project_settings,
        is_running,
        has_background_work,
        run_status,
        subagents,
        recovery,
        owning_vm: None,
        available_commands,
    })
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{
        HarnessId, ManagerBlockPayloadDto, ManagerRecoveryTargetKind, ManagerRole,
        ManagerTurnRecoveryDto,
    };
    use beamshift_core::ledger::{
        BlockId, BlockPayload, CompactionCause, ConversationId, ConversationKind, LedgerStore,
        NewBlock, ReasoningEffort, RenderVersion, Role, StatusKind,
    };
    use beamshift_core::manager_catalog::{CatalogModel, CatalogWriteGate, ManagerCatalogStore};
    use beamshift_core::project::ProjectId;

    use crate::manager_api::delete_conversation_tests::{
        DeleteTestError, TestManagerFixture, create_test_project, load_conversation_response,
    };

    use super::{load_conversation_blocks_for_kind, load_conversation_tail_for_kind};

    fn seed_long_conversation_with_handoff(
        fixture: &TestManagerFixture,
        project_slug: &str,
    ) -> Result<(ProjectId, ConversationId, Vec<BlockId>, HarnessId), DeleteTestError> {
        let cc = HarnessId::parse("cc")?;
        let agy = HarnessId::parse("agy")?;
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

        let project_id = create_test_project(&fixture.store, project_slug, &fixture.dir.path)?;
        let mut initial_blocks = vec![NewBlock::hidden(BlockPayload::ConversationConfig {
            harness: cc.as_str().to_owned(),
            model: String::from("cc-alpha"),
            reasoning_effort: ReasoningEffort::Medium,
        })];
        for turn in 0..35 {
            if turn == 20 {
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
            if turn == 20 {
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

    #[tokio::test]
    async fn tail_load_and_older_pages_reconstruct_full_history() -> Result<(), DeleteTestError> {
        let fixture = TestManagerFixture::new("beamshift-pagination-pages").await?;
        let (project_id, conv_id, _, agy) =
            seed_long_conversation_with_handoff(&fixture, "proj-page")?;

        let initial = load_conversation_response(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.harnesses,
            project_id.clone(),
            Some(conv_id.as_i64()),
        )
        .await?;

        assert!(initial.has_more_before);
        assert!(initial.oldest_loaded_block_id.is_some());
        assert!(initial.newest_loaded_block_id.is_some());
        assert!(initial.blocks.len() < 70);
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
        let mut cursor = initial.oldest_loaded_block_id;
        let mut has_more = initial.has_more_before;
        while has_more {
            let before = cursor.ok_or(crate::manager_api::ManagerApiError::Storage)?;
            let older = load_conversation_blocks_for_kind(
                &fixture.store,
                &fixture.harnesses,
                project_id.clone(),
                ConversationKind::Manager,
                conv_id,
                BlockId::new(before),
                None,
            )
            .await?;
            assert!(!older.blocks.is_empty());
            let mut next = older.blocks;
            next.extend(assembled);
            assembled = next;
            cursor = older.oldest_loaded_block_id;
            has_more = older.has_more_before;
        }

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

    async fn fetch_tail(
        fixture: &TestManagerFixture,
        project_id: &ProjectId,
        conv_id: ConversationId,
        after: Option<BlockId>,
    ) -> Result<beamshift_contracts::ManagerBlocksTailResponse, DeleteTestError> {
        Ok(load_conversation_tail_for_kind(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.harnesses,
            project_id.clone(),
            ConversationKind::Manager,
            conv_id,
            after,
        )
        .await?)
    }

    #[tokio::test]
    async fn incremental_tail_tracks_updates_recovery_and_stale_cursor()
    -> Result<(), DeleteTestError> {
        let fixture = TestManagerFixture::new("beamshift-pagination-tail").await?;
        let (project_id, conv_id, ids, _) =
            seed_long_conversation_with_handoff(&fixture, "proj-tail")?;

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
        assert!(!tail_1.reset_required);
        assert_eq!(tail_1.blocks.len(), 2);
        assert_eq!(tail_1.newest_loaded_block_id, Some(new_ids[1].as_i64()));
        assert!(tail_1.blocks.iter().any(|b| {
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
        assert!(!tail_2.reset_required);
        assert_eq!(tail_2.blocks.len(), 2);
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
        assert!(stale_tail.reset_required);
        assert!(stale_tail.blocks.is_empty());

        fixture.finish().await;
        Ok(())
    }
}
