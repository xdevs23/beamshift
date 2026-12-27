// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::extract::{FromRef, Path, State};
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use beamshift_contracts::{
    HarnessId, ManagerConversationSettingsDto, ManagerRecoveryTargetKind, ManagerTurnRecoveryDto,
    RecoverManagerTurnMode, RecoverManagerTurnRequest, RecoverManagerTurnResponse,
};
use beamshift_core::access::{AccessLinkId, Permission, RoleId};
use beamshift_core::change::{ChangeScope, ChangeSignal, ChangeTopic};
use beamshift_core::ledger::{
    Block, BlockId, BlockPayload, CasOutcome, Conversation, ConversationId, ConversationKind,
    LedgerStore,
};
use beamshift_core::manager_session::ManagerSessionStore;
use beamshift_core::project::ProjectId;
use beamshift_ledger::agency::{RecoverableTail, recoverable_tail, turn_retry_block};
use beamshift_store::SqliteStore;

use crate::auth::AuthenticatedSession;
use crate::bus::ChangeHub;
use crate::harness_policy::HarnessPolicy;
use crate::manager_catalog::resolve_config;
use crate::manager_conversation::{self, MAX_CAS_ATTEMPTS, observed_state};
use crate::manager_records::active_conversation_config;
use crate::manager_runner::ManagerRunner;
use crate::manager_vm::ManagerVmPool;
use crate::routes::ServerContext;
use crate::session_mutex::{self, SessionMutexContext};

use super::{
    ManagerApiError, ensure_manager_harness_allowed, ensure_scope_exists,
    load_allowed_catalog_models, load_scoped_conversation_by_kind, run_storage,
};

#[derive(Clone)]
pub struct RecoverApiState {
    pub store: Arc<SqliteStore>,
    pub harnesses: Arc<HarnessPolicy>,
    pub manager_runner: Arc<ManagerRunner>,
    pub manager_vms: Arc<ManagerVmPool>,
    pub bus: Arc<ChangeHub>,
    pub session_mutex: Option<SessionMutexContext>,
}

impl FromRef<Arc<ServerContext>> for RecoverApiState {
    fn from_ref(context: &Arc<ServerContext>) -> Self {
        Self {
            store: Arc::clone(&context.store),
            harnesses: Arc::clone(&context.harnesses),
            manager_runner: Arc::clone(&context.manager_runner),
            manager_vms: Arc::clone(&context.manager_vms),
            bus: Arc::clone(&context.bus),
            session_mutex: Some(SessionMutexContext::from_context(context)),
        }
    }
}

pub fn recover_routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    RecoverApiState: FromRef<S>,
{
    Router::new()
        .route(
            "/api/projects/{id}/manager/conversations/{conv_id}/recover",
            post(recover_conversation),
        )
        .route(
            "/api/projects/{id}/sessions/conversations/{conv_id}/recover",
            post(recover_session_conversation),
        )
        .route(
            "/api/scratch/conversations/{conv_id}/recover",
            post(recover_scratch_conversation),
        )
}

enum RecoveryCommitOutcome {
    AppendedRetry { frontier_block_id: BlockId },
    WakeExisting { frontier_block_id: BlockId },
}

fn can_resume_conversation_session(
    store: &SqliteStore,
    conv_id: ConversationId,
    active_harness: Option<&HarnessId>,
) -> Result<bool, ManagerApiError> {
    let existing_session = store
        .get_manager_session(conv_id)
        .map_err(|err| ManagerApiError::from_store(&err))?;
    Ok(existing_session.as_ref().is_some_and(|session| {
        session.harness_session_id.is_some()
            && active_harness.is_none_or(|harness| *harness == session.harness)
    }))
}

pub(crate) fn derive_conversation_recovery(
    store: &SqliteStore,
    conv: &Conversation,
    raw_blocks: &[Block],
    settings: Option<&ManagerConversationSettingsDto>,
    is_running: bool,
) -> Result<Option<ManagerTurnRecoveryDto>, ManagerApiError> {
    if is_running {
        return Ok(None);
    }
    let Some(tail) = recoverable_tail(conv, raw_blocks) else {
        return Ok(None);
    };
    let can_resume =
        can_resume_conversation_session(store, conv.id, settings.map(|cfg| &cfg.harness))?;
    let (target_block_id, kind) = match tail {
        RecoverableTail::TurnError { block_id } => {
            (block_id.as_i64(), ManagerRecoveryTargetKind::TurnError)
        }
        RecoverableTail::Interrupted { block_id } => {
            (block_id.as_i64(), ManagerRecoveryTargetKind::Interrupted)
        }
        RecoverableTail::UnansweredTrigger { block_id } => {
            (block_id.as_i64(), ManagerRecoveryTargetKind::UnansweredTurn)
        }
    };
    Ok(Some(ManagerTurnRecoveryDto {
        target_block_id,
        kind,
        can_resume,
    }))
}

pub async fn recover_conversation(
    session: AuthenticatedSession,
    State(state): State<RecoverApiState>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
    Json(payload): Json<RecoverManagerTurnRequest>,
) -> Result<(StatusCode, Json<RecoverManagerTurnResponse>), ManagerApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectManagerWrite, &pid)
        .map_err(ManagerApiError::Auth)?;
    let conv_id = ConversationId::new(raw_conv_id);
    let response = recover_scoped_conversation_for_kind(
        &state,
        Some(pid),
        ConversationKind::Manager,
        conv_id,
        payload,
        Some((session.session.role_id, Some(session.session.link_id))),
    )
    .await?;
    Ok((StatusCode::OK, Json(response)))
}

pub async fn recover_session_conversation(
    session: AuthenticatedSession,
    State(state): State<RecoverApiState>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
    Json(payload): Json<RecoverManagerTurnRequest>,
) -> Result<(StatusCode, Json<RecoverManagerTurnResponse>), ManagerApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectVmUse, &pid)
        .map_err(ManagerApiError::Auth)?;
    let conv_id = ConversationId::new(raw_conv_id);
    let response = recover_scoped_conversation_for_kind(
        &state,
        Some(pid),
        ConversationKind::Coding,
        conv_id,
        payload,
        Some((session.session.role_id, Some(session.session.link_id))),
    )
    .await?;
    Ok((StatusCode::OK, Json(response)))
}

pub async fn recover_scratch_conversation(
    session: AuthenticatedSession,
    State(state): State<RecoverApiState>,
    Path(raw_conv_id): Path<i64>,
    Json(payload): Json<RecoverManagerTurnRequest>,
) -> Result<(StatusCode, Json<RecoverManagerTurnResponse>), ManagerApiError> {
    session
        .require_untargeted(Permission::HostScratchUse)
        .map_err(ManagerApiError::Auth)?;
    let conv_id = ConversationId::new(raw_conv_id);
    let response = recover_scoped_conversation_for_kind(
        &state,
        None,
        ConversationKind::Scratch,
        conv_id,
        payload,
        Some((session.session.role_id, Some(session.session.link_id))),
    )
    .await?;
    Ok((StatusCode::OK, Json(response)))
}

struct RecoveryCommitInput<'a> {
    project_id: Option<&'a ProjectId>,
    kind: ConversationKind,
    conv_id: ConversationId,
    mode: RecoverManagerTurnMode,
    target_block_id: BlockId,
}

async fn recover_scoped_conversation_for_kind(
    state: &RecoverApiState,
    project_id: Option<ProjectId>,
    kind: ConversationKind,
    conv_id: ConversationId,
    request: RecoverManagerTurnRequest,
    access_binding: Option<(RoleId, Option<AccessLinkId>)>,
) -> Result<RecoverManagerTurnResponse, ManagerApiError> {
    let coding_lifecycle_guard = if kind == ConversationKind::Coding {
        let mutex_ctx = state
            .session_mutex
            .as_ref()
            .ok_or(ManagerApiError::Storage)?;
        let guard = mutex_ctx.project_lifecycle_lock.lock().await;
        if let Some(pid) = project_id.as_ref() {
            session_mutex::enforce_coding_conversation_launch_guards(mutex_ctx, pid, Some(conv_id))
                .await
                .map_err(ManagerApiError::Worktree)?;
        }
        Some(guard)
    } else {
        None
    };

    let store_for_recover = Arc::clone(&state.store);
    let harnesses_for_recover = Arc::clone(&state.harnesses);
    let runner_for_recover = Arc::clone(&state.manager_runner);
    let manager_vms_for_recover = Arc::clone(&state.manager_vms);
    let recover_project_id = project_id.clone();
    let target_block_id = BlockId::new(request.target_block_id);
    let mode = request.mode;

    state
        .manager_runner
        .with_conversation_stop_lock(conv_id, || async move {
            let runner_for_storage = Arc::clone(&runner_for_recover);
            let outcome = run_storage(&store_for_recover, move |store| {
                commit_turn_recovery(
                    store,
                    &harnesses_for_recover,
                    &runner_for_storage,
                    &RecoveryCommitInput {
                        project_id: recover_project_id.as_ref(),
                        kind,
                        conv_id,
                        mode,
                        target_block_id,
                    },
                )
            })
            .await?;

            if let Some((role_id, link_id)) = access_binding {
                manager_vms_for_recover
                    .record_conversation_access_binding(conv_id, role_id, link_id)
                    .await;
            }

            let frontier_block_id = match outcome {
                RecoveryCommitOutcome::AppendedRetry { frontier_block_id } => frontier_block_id,
                RecoveryCommitOutcome::WakeExisting { frontier_block_id } => {
                    runner_for_recover.reset_dispatch_for_recovery(conv_id);
                    frontier_block_id
                }
            };
            runner_for_recover.wake_with_recovery(conv_id, frontier_block_id, mode);
            Ok::<(), ManagerApiError>(())
        })
        .await?;
    drop(coding_lifecycle_guard);

    let scope = project_id.map_or(ChangeScope::Scratch, ChangeScope::Project);
    state
        .bus
        .push(ChangeSignal::scoped(ChangeTopic::Ledger, scope));
    Ok(RecoverManagerTurnResponse {
        conversation_id: conv_id.as_i64(),
        mode,
    })
}

fn ensure_recovery_harness_allowed(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    loaded: &crate::manager_conversation::LoadedAllowedCatalog,
    conv_id: ConversationId,
    active_cfg: Option<&crate::manager_catalog::ConversationConfig>,
) -> Result<(), ManagerApiError> {
    let catalog = loaded.as_ref(harnesses);
    if let Some(cfg) = active_cfg {
        drop(
            manager_conversation::ensure_existing_config_allowed(&catalog, cfg)
                .map_err(ManagerApiError::from_service)?,
        );
        Ok(())
    } else if let Some(session) = store
        .get_manager_session(conv_id)
        .map_err(|err| ManagerApiError::from_store(&err))?
    {
        manager_conversation::ensure_session_harness_usable(&catalog, &session.harness)
            .map_err(ManagerApiError::from_service)
    } else {
        let resolved = resolve_config(&catalog.selection_ctx(), None, None, None, None)
            .map_err(ManagerApiError::InvalidSelection)?;
        ensure_manager_harness_allowed(harnesses, &loaded.allowed, &resolved.harness)
    }
}

fn commit_turn_recovery(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    manager_runner: &ManagerRunner,
    input: &RecoveryCommitInput<'_>,
) -> Result<RecoveryCommitOutcome, ManagerApiError> {
    let RecoveryCommitInput {
        project_id,
        kind,
        conv_id,
        mode,
        target_block_id,
    } = *input;
    ensure_scope_exists(store, project_id)?;
    drop(load_scoped_conversation_by_kind(
        store, project_id, kind, conv_id,
    )?);

    if manager_runner.has_active_or_pending_turn(conv_id) {
        return Err(ManagerApiError::TurnAlreadyRunning {
            id: conv_id.as_i64(),
        });
    }
    let has_streaming_tails = !store
        .list_streaming_tails(conv_id)
        .map_err(|err| ManagerApiError::from_store(&err))?
        .is_empty();
    if has_streaming_tails {
        return Err(ManagerApiError::TurnAlreadyRunning {
            id: conv_id.as_i64(),
        });
    }

    let loaded = load_allowed_catalog_models(store, harnesses)?;
    for _ in 0..MAX_CAS_ATTEMPTS {
        let conversation = load_scoped_conversation_by_kind(store, project_id, kind, conv_id)?;
        let blocks = store
            .list_blocks(conv_id)
            .map_err(|err| ManagerApiError::from_store(&err))?;

        let active_cfg = active_conversation_config(&blocks);
        ensure_recovery_harness_allowed(store, harnesses, &loaded, conv_id, active_cfg.as_ref())?;

        let Some(tail) = recoverable_tail(&conversation, &blocks) else {
            return Err(ManagerApiError::TurnNotRecoverable {
                id: conv_id.as_i64(),
            });
        };
        if tail.block_id() != target_block_id {
            return Err(ManagerApiError::RecoveryTargetChanged);
        }
        if mode == RecoverManagerTurnMode::Resume
            && !can_resume_conversation_session(
                store,
                conv_id,
                active_cfg.as_ref().map(|cfg| &cfg.harness),
            )?
        {
            return Err(ManagerApiError::ResumeUnavailable);
        }

        let retry_target = match tail {
            RecoverableTail::TurnError { block_id } | RecoverableTail::Interrupted { block_id } => {
                Some(block_id)
            }
            RecoverableTail::UnansweredTrigger { block_id } => blocks
                .iter()
                .find(|block| block.id == block_id)
                .filter(|block| {
                    matches!(
                        block.payload,
                        BlockPayload::ToolResult { .. } | BlockPayload::ToolError { .. }
                    )
                })
                .map(|block| block.id),
        };

        let Some(target_id) = retry_target else {
            return Ok(RecoveryCommitOutcome::WakeExisting {
                frontier_block_id: tail.block_id(),
            });
        };

        let batch = [turn_retry_block(target_id)];
        match store
            .append_blocks_if_unchanged(conv_id, observed_state(&conversation, &blocks), &batch)
            .map_err(|err| ManagerApiError::from_store(&err))?
        {
            CasOutcome::Appended(ids) => {
                let [frontier_block_id] = ids.as_slice() else {
                    return Err(ManagerApiError::Storage);
                };
                return Ok(RecoveryCommitOutcome::AppendedRetry {
                    frontier_block_id: *frontier_block_id,
                });
            }
            CasOutcome::Stale { .. } => {}
        }
    }
    Err(ManagerApiError::Conflict)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::http::StatusCode;
    use beamshift_contracts::{
        ApiErrorResponse, ForkManagerContinuationKind, ForkManagerContinuationRequest, HarnessId,
        ManagerRecoveryTargetKind, ManagerTurnRecoveryDto, ReasoningEffortLevel,
        RecoverManagerTurnMode, RecoverManagerTurnRequest, RecoverManagerTurnResponse,
    };
    use beamshift_core::ledger::{
        BlockPayload, LedgerStore, NewBlock, ReasoningEffort, Role, StatusKind,
    };
    use beamshift_core::manager_catalog::{CatalogModel, CatalogWriteGate, ManagerCatalogStore};
    use beamshift_core::manager_session::{HarnessSessionId, ManagerSessionStore};
    use beamshift_core::subagent::{NewSubagentRun, SubagentStore};
    use beamshift_ledger::agency::unresumed_interrupt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_util::sync::CancellationToken;

    use crate::manager_api::ManagerApiError;
    use crate::manager_api::delete_conversation_tests::{
        DeleteTestError, TestManagerFixture, create_test_project,
        fork_project_conversation_continuation, load_conversation_response,
    };

    use super::{RecoverApiState, recover_routes, recover_scoped_conversation_for_kind};

    async fn recover_project_conversation(
        state: &RecoverApiState,
        project_id: beamshift_core::project::ProjectId,
        conv_id: beamshift_core::ledger::ConversationId,
        request: RecoverManagerTurnRequest,
    ) -> Result<RecoverManagerTurnResponse, ManagerApiError> {
        recover_scoped_conversation_for_kind(
            state,
            Some(project_id),
            beamshift_core::ledger::ConversationKind::Manager,
            conv_id,
            request,
            None,
        )
        .await
    }

    fn recover_state(fixture: &TestManagerFixture) -> RecoverApiState {
        RecoverApiState {
            store: Arc::clone(&fixture.store),
            harnesses: Arc::clone(&fixture.harnesses),
            manager_vms: Arc::clone(&fixture.pool),
            manager_runner: Arc::clone(&fixture.runner),
            bus: Arc::clone(&fixture.bus),
            session_mutex: None,
        }
    }

    async fn post_recover_http(
        addr: std::net::SocketAddr,
        path: &str,
        body: &str,
    ) -> Result<(StatusCode, String), DeleteTestError> {
        let mut stream = TcpStream::connect(addr).await?;
        let request = format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await?;
        stream.flush().await?;
        let mut raw = Vec::new();
        let read_bytes = stream.read_to_end(&mut raw).await?;
        assert!(read_bytes > 0);
        let text = String::from_utf8(raw).map_err(|_| ManagerApiError::Storage)?;
        let (head, response_body) = text
            .split_once("\r\n\r\n")
            .ok_or(ManagerApiError::Storage)?;
        let status_code: u16 = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse().ok())
            .ok_or(ManagerApiError::Storage)?;
        let status = StatusCode::from_u16(status_code).map_err(|_| ManagerApiError::Storage)?;
        Ok((status, response_body.to_owned()))
    }

    fn seed_pi_catalog(
        fixture: &TestManagerFixture,
        pi: &HarnessId,
    ) -> Result<(), DeleteTestError> {
        let updated = fixture.store.replace_harness_models_if_allowed(
            pi,
            CatalogWriteGate::Unconditional,
            &[CatalogModel {
                harness: pi.clone(),
                id: String::from("pi-default"),
                name: String::from("Pi Default"),
                provider: None,
                context: None,
                default_effort: ReasoningEffort::Medium,
                supported_efforts: vec![ReasoningEffort::Medium, ReasoningEffort::High],
            }],
        )?;
        assert!(updated);
        Ok(())
    }

    fn try_recv_wake(
        fixture: &mut TestManagerFixture,
    ) -> Option<beamshift_core::ledger::ConversationId> {
        fixture.wake_rx.as_mut().and_then(|rx| rx.try_recv().ok())
    }

    #[tokio::test]
    async fn retry_after_turn_error_appends_hidden_retry_wakes_once_and_rejects_double_submit()
    -> Result<(), DeleteTestError> {
        let mut fixture = TestManagerFixture::new("beamshift-recover-retry").await?;
        let pi = HarnessId::parse("pi")?;
        seed_pi_catalog(&fixture, &pi)?;
        let project_id = create_test_project(&fixture.store, "proj-retry", &fixture.dir.path)?;
        let (conv, ids) = fixture.store.create_conversation_with_blocks(
            &project_id,
            &[
                NewBlock::hidden(BlockPayload::ConversationConfig {
                    harness: pi.as_str().to_owned(),
                    model: String::from("pi-default"),
                    reasoning_effort: ReasoningEffort::Medium,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("analyze logs"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::TurnError {
                    message: String::from("upstream 503"),
                }),
            ],
        )?;
        let error_block_id = ids[2];

        let before = load_conversation_response(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.harnesses,
            project_id.clone(),
            Some(conv.id.as_i64()),
        )
        .await?;
        assert_eq!(
            before.recovery,
            Some(ManagerTurnRecoveryDto {
                target_block_id: error_block_id.as_i64(),
                kind: ManagerRecoveryTargetKind::TurnError,
                can_resume: false,
            })
        );

        let state = recover_state(&fixture);
        let recovered = recover_project_conversation(
            &state,
            project_id.clone(),
            conv.id,
            RecoverManagerTurnRequest {
                mode: RecoverManagerTurnMode::Retry,
                target_block_id: error_block_id.as_i64(),
            },
        )
        .await?;
        assert_eq!(recovered.conversation_id, conv.id.as_i64());
        assert_eq!(recovered.mode, RecoverManagerTurnMode::Retry);
        assert_eq!(try_recv_wake(&mut fixture), Some(conv.id));

        let blocks = fixture.store.list_blocks(conv.id)?;
        let user_blocks = blocks
            .iter()
            .filter(|block| {
                matches!(
                    block.payload,
                    BlockPayload::Text {
                        role: Role::User,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(user_blocks, 1);
        assert!(matches!(
            blocks.last(),
            Some(block) if !block.frontend_visible
                && block.payload == BlockPayload::TurnRetry {
                    for_error_block_id: error_block_id,
                }
        ));

        let duplicate = recover_project_conversation(
            &state,
            project_id,
            conv.id,
            RecoverManagerTurnRequest {
                mode: RecoverManagerTurnMode::Retry,
                target_block_id: error_block_id.as_i64(),
            },
        )
        .await;
        assert!(matches!(
            duplicate,
            Err(ManagerApiError::TurnAlreadyRunning { id }) if id == conv.id.as_i64()
        ));

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn ledger_double_recovery_rejects_stale_turn_error_even_after_pending_wake_drained()
    -> Result<(), DeleteTestError> {
        let mut fixture = TestManagerFixture::new("beamshift-recover-ledger-guard").await?;
        let pi = HarnessId::parse("pi")?;
        seed_pi_catalog(&fixture, &pi)?;
        let project_id = create_test_project(&fixture.store, "proj-guard", &fixture.dir.path)?;
        let (conv, ids) = fixture.store.create_conversation_with_blocks(
            &project_id,
            &[
                NewBlock::hidden(BlockPayload::ConversationConfig {
                    harness: pi.as_str().to_owned(),
                    model: String::from("pi-default"),
                    reasoning_effort: ReasoningEffort::Medium,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("check logs"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::TurnError {
                    message: String::from("timeout"),
                }),
            ],
        )?;
        let error_block_id = ids[2];
        let state = recover_state(&fixture);

        let first = recover_project_conversation(
            &state,
            project_id.clone(),
            conv.id,
            RecoverManagerTurnRequest {
                mode: RecoverManagerTurnMode::Retry,
                target_block_id: error_block_id.as_i64(),
            },
        )
        .await?;
        assert_eq!(first.mode, RecoverManagerTurnMode::Retry);
        assert_eq!(try_recv_wake(&mut fixture), Some(conv.id));

        fixture.runner.forget_conversation(conv.id);
        assert!(!fixture.runner.is_turn_running(conv.id));

        let blocks_after_first = fixture.store.list_blocks(conv.id)?;
        assert_eq!(blocks_after_first.len(), 4);
        let retry_block_id = blocks_after_first[3].id;

        let second_same_error = recover_project_conversation(
            &state,
            project_id.clone(),
            conv.id,
            RecoverManagerTurnRequest {
                mode: RecoverManagerTurnMode::Retry,
                target_block_id: error_block_id.as_i64(),
            },
        )
        .await;
        assert!(matches!(
            second_same_error,
            Err(ManagerApiError::RecoveryTargetChanged)
        ));
        assert_eq!(fixture.store.list_blocks(conv.id)?.len(), 4);

        let wake_stranded_retry = recover_project_conversation(
            &state,
            project_id,
            conv.id,
            RecoverManagerTurnRequest {
                mode: RecoverManagerTurnMode::Retry,
                target_block_id: retry_block_id.as_i64(),
            },
        )
        .await?;
        assert_eq!(wake_stranded_retry.mode, RecoverManagerTurnMode::Retry);
        assert_eq!(try_recv_wake(&mut fixture), Some(conv.id));
        assert_eq!(fixture.store.list_blocks(conv.id)?.len(), 4);

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn recover_rejects_stale_target_and_unavailable_resume_with_conflict()
    -> Result<(), DeleteTestError> {
        let fixture = TestManagerFixture::new("beamshift-recover-conflicts").await?;
        let pi = HarnessId::parse("pi")?;
        let cc = HarnessId::parse("cc")?;
        seed_pi_catalog(&fixture, &pi)?;
        let project_id = create_test_project(&fixture.store, "proj-conflict", &fixture.dir.path)?;
        let (conv, ids) = fixture.store.create_conversation_with_blocks(
            &project_id,
            &[
                NewBlock::hidden(BlockPayload::ConversationConfig {
                    harness: pi.as_str().to_owned(),
                    model: String::from("pi-default"),
                    reasoning_effort: ReasoningEffort::Medium,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("inspect"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::TurnError {
                    message: String::from("503"),
                }),
            ],
        )?;
        let state = recover_state(&fixture);

        let stale_target = recover_project_conversation(
            &state,
            project_id.clone(),
            conv.id,
            RecoverManagerTurnRequest {
                mode: RecoverManagerTurnMode::Retry,
                target_block_id: ids[1].as_i64(),
            },
        )
        .await;
        assert!(matches!(
            stale_target,
            Err(ManagerApiError::RecoveryTargetChanged)
        ));

        let no_session_resume = recover_project_conversation(
            &state,
            project_id.clone(),
            conv.id,
            RecoverManagerTurnRequest {
                mode: RecoverManagerTurnMode::Resume,
                target_block_id: ids[2].as_i64(),
            },
        )
        .await;
        assert!(matches!(
            no_session_resume,
            Err(ManagerApiError::ResumeUnavailable)
        ));

        let sid = HarnessSessionId::new(String::from("cc-sess-1"));
        let persisted = fixture
            .store
            .upsert_manager_session(conv.id, &cc, Some(&sid), None)?;
        assert_eq!(persisted.harness, cc);

        let mismatched_harness_resume = recover_project_conversation(
            &state,
            project_id,
            conv.id,
            RecoverManagerTurnRequest {
                mode: RecoverManagerTurnMode::Resume,
                target_block_id: ids[2].as_i64(),
            },
        )
        .await;
        assert!(matches!(
            mismatched_harness_resume,
            Err(ManagerApiError::ResumeUnavailable)
        ));

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn recover_http_route_enforces_target_resume_and_returns_ok()
    -> Result<(), DeleteTestError> {
        let mut fixture = TestManagerFixture::new("beamshift-recover-http").await?;
        let pi = HarnessId::parse("pi")?;
        seed_pi_catalog(&fixture, &pi)?;
        let project_id = create_test_project(&fixture.store, "proj-http", &fixture.dir.path)?;
        let (conv, ids) = fixture.store.create_conversation_with_blocks(
            &project_id,
            &[
                NewBlock::hidden(BlockPayload::ConversationConfig {
                    harness: pi.as_str().to_owned(),
                    model: String::from("pi-default"),
                    reasoning_effort: ReasoningEffort::Medium,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("audit board"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::TurnError {
                    message: String::from("network error"),
                }),
            ],
        )?;

        let owner = crate::auth_test_support::owner_session(&fixture.store)?;
        let app = recover_routes()
            .layer(axum::Extension(owner))
            .with_state(recover_state(&fixture));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let shutdown = CancellationToken::new();
        let server_shutdown = shutdown.clone();
        let server = tokio::spawn(async move {
            let result = axum::serve(listener, app)
                .with_graceful_shutdown(async move { server_shutdown.cancelled().await })
                .await;
            assert!(result.is_ok());
        });

        let path = format!(
            "/api/projects/{}/manager/conversations/{}/recover",
            project_id.as_str(),
            conv.id.as_i64()
        );

        let stale_body = serde_json::to_string(&RecoverManagerTurnRequest {
            mode: RecoverManagerTurnMode::Retry,
            target_block_id: ids[1].as_i64(),
        })
        .map_err(|_| ManagerApiError::Storage)?;
        let (stale_status, stale_resp_body) = post_recover_http(addr, &path, &stale_body).await?;
        assert_eq!(stale_status, StatusCode::CONFLICT);
        let stale_err: ApiErrorResponse =
            serde_json::from_str(&stale_resp_body).map_err(|_| ManagerApiError::Storage)?;
        assert_eq!(stale_err.code, "recovery_target_changed");

        let resume_body = serde_json::to_string(&RecoverManagerTurnRequest {
            mode: RecoverManagerTurnMode::Resume,
            target_block_id: ids[2].as_i64(),
        })
        .map_err(|_| ManagerApiError::Storage)?;
        let (resume_status, resume_resp_body) =
            post_recover_http(addr, &path, &resume_body).await?;
        assert_eq!(resume_status, StatusCode::CONFLICT);
        let resume_err: ApiErrorResponse =
            serde_json::from_str(&resume_resp_body).map_err(|_| ManagerApiError::Storage)?;
        assert_eq!(resume_err.code, "resume_unavailable");

        let ok_body = serde_json::to_string(&RecoverManagerTurnRequest {
            mode: RecoverManagerTurnMode::Retry,
            target_block_id: ids[2].as_i64(),
        })
        .map_err(|_| ManagerApiError::Storage)?;
        let (ok_status, ok_resp_body) = post_recover_http(addr, &path, &ok_body).await?;
        assert_eq!(ok_status, StatusCode::OK);
        let ok_resp: RecoverManagerTurnResponse =
            serde_json::from_str(&ok_resp_body).map_err(|_| ManagerApiError::Storage)?;
        assert_eq!(
            ok_resp,
            RecoverManagerTurnResponse {
                conversation_id: conv.id.as_i64(),
                mode: RecoverManagerTurnMode::Retry,
            }
        );
        assert_eq!(try_recv_wake(&mut fixture), Some(conv.id));

        shutdown.cancel();
        let joined = server.await;
        assert!(joined.is_ok());
        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn resume_after_interrupt_reports_resumable_session_and_clears_interrupt()
    -> Result<(), DeleteTestError> {
        let mut fixture = TestManagerFixture::new("beamshift-recover-resume").await?;
        let pi = HarnessId::parse("pi")?;
        seed_pi_catalog(&fixture, &pi)?;
        let project_id = create_test_project(&fixture.store, "proj-resume", &fixture.dir.path)?;
        let (conv, ids) = fixture.store.create_conversation_with_blocks(
            &project_id,
            &[
                NewBlock::hidden(BlockPayload::ConversationConfig {
                    harness: pi.as_str().to_owned(),
                    model: String::from("pi-default"),
                    reasoning_effort: ReasoningEffort::Medium,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("draft migration"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::Status {
                    kind: StatusKind::Interrupted { detail: None },
                }),
            ],
        )?;
        let interrupted_id = ids[2];
        let sid = HarnessSessionId::new(String::from("sess-live-42"));
        let session = fixture
            .store
            .upsert_manager_session(conv.id, &pi, Some(&sid), None)?;
        assert_eq!(session.harness_session_id, Some(sid));

        let before = load_conversation_response(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.harnesses,
            project_id.clone(),
            Some(conv.id.as_i64()),
        )
        .await?;
        assert_eq!(
            before.recovery,
            Some(ManagerTurnRecoveryDto {
                target_block_id: interrupted_id.as_i64(),
                kind: ManagerRecoveryTargetKind::Interrupted,
                can_resume: true,
            })
        );

        let state = recover_state(&fixture);
        let recovered = recover_project_conversation(
            &state,
            project_id,
            conv.id,
            RecoverManagerTurnRequest {
                mode: RecoverManagerTurnMode::Resume,
                target_block_id: interrupted_id.as_i64(),
            },
        )
        .await?;
        assert_eq!(recovered.mode, RecoverManagerTurnMode::Resume);
        assert_eq!(try_recv_wake(&mut fixture), Some(conv.id));

        let updated_conv = fixture.store.get_conversation(conv.id)?.ok_or(
            ManagerApiError::ConversationNotFound {
                id: conv.id.as_i64(),
            },
        )?;
        let blocks = fixture.store.list_blocks(conv.id)?;
        assert_eq!(unresumed_interrupt(&updated_conv, &blocks), None);

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn recover_rejects_completed_cross_project_and_non_manager_conversations()
    -> Result<(), DeleteTestError> {
        let fixture = TestManagerFixture::new("beamshift-recover-reject").await?;
        let pi = HarnessId::parse("pi")?;
        seed_pi_catalog(&fixture, &pi)?;
        let project_a = create_test_project(&fixture.store, "proj-a", &fixture.dir.path)?;
        let project_b = create_test_project(&fixture.store, "proj-b", &fixture.dir.path)?;
        let (completed, _) = fixture.store.create_conversation_with_blocks(
            &project_a,
            &[
                NewBlock::hidden(BlockPayload::ConversationConfig {
                    harness: pi.as_str().to_owned(),
                    model: String::from("pi-default"),
                    reasoning_effort: ReasoningEffort::Medium,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("hello"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("done"),
                    queued_from: None,
                }),
            ],
        )?;

        let snap = load_conversation_response(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.harnesses,
            project_a.clone(),
            Some(completed.id.as_i64()),
        )
        .await?;
        assert_eq!(snap.recovery, None);

        let state = recover_state(&fixture);
        let rejected = recover_project_conversation(
            &state,
            project_a.clone(),
            completed.id,
            RecoverManagerTurnRequest {
                mode: RecoverManagerTurnMode::Retry,
                target_block_id: 1,
            },
        )
        .await;
        assert!(matches!(
            rejected,
            Err(ManagerApiError::TurnNotRecoverable { id }) if id == completed.id.as_i64()
        ));

        let wrong_project = recover_project_conversation(
            &state,
            project_b,
            completed.id,
            RecoverManagerTurnRequest {
                mode: RecoverManagerTurnMode::Retry,
                target_block_id: 1,
            },
        )
        .await;
        assert!(matches!(
            wrong_project,
            Err(ManagerApiError::ConversationNotFound { id }) if id == completed.id.as_i64()
        ));

        let subagent = fixture.store.create_subagent(&NewSubagentRun {
            project_id: project_a.clone(),
            parent_conversation_id: completed.id,
            parent_subagent_id: None,
            role: String::from("researcher"),
            task_prompt: String::from("audit"),
            workspace_subdir: String::from("sub-1"),
            harness: pi,
            model: String::from("pi-default"),
            reasoning_effort: ReasoningEffort::Medium,
            depth: 1,
        })?;
        let non_manager = recover_project_conversation(
            &state,
            project_a,
            subagent.ledger_conversation_id,
            RecoverManagerTurnRequest {
                mode: RecoverManagerTurnMode::Retry,
                target_block_id: 1,
            },
        )
        .await;
        assert!(matches!(
            non_manager,
            Err(ManagerApiError::ConversationNotFound { id })
                if id == subagent.ledger_conversation_id.as_i64()
        ));

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn recover_wakes_stranded_unanswered_user_turn_without_duplicating_message()
    -> Result<(), DeleteTestError> {
        let mut fixture = TestManagerFixture::new("beamshift-recover-stranded").await?;
        let pi = HarnessId::parse("pi")?;
        seed_pi_catalog(&fixture, &pi)?;
        let project_id = create_test_project(&fixture.store, "proj-stranded", &fixture.dir.path)?;
        let (conv, ids) = fixture.store.create_conversation_with_blocks(
            &project_id,
            &[
                NewBlock::hidden(BlockPayload::ConversationConfig {
                    harness: pi.as_str().to_owned(),
                    model: String::from("pi-default"),
                    reasoning_effort: ReasoningEffort::Medium,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("legacy stranded turn"),
                    queued_from: None,
                }),
            ],
        )?;

        let snap = load_conversation_response(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.harnesses,
            project_id.clone(),
            Some(conv.id.as_i64()),
        )
        .await?;
        assert_eq!(
            snap.recovery,
            Some(ManagerTurnRecoveryDto {
                target_block_id: ids[1].as_i64(),
                kind: ManagerRecoveryTargetKind::UnansweredTurn,
                can_resume: false,
            })
        );

        let state = recover_state(&fixture);
        let recovered = recover_project_conversation(
            &state,
            project_id,
            conv.id,
            RecoverManagerTurnRequest {
                mode: RecoverManagerTurnMode::Retry,
                target_block_id: ids[1].as_i64(),
            },
        )
        .await?;
        assert_eq!(recovered.conversation_id, conv.id.as_i64());
        assert_eq!(try_recv_wake(&mut fixture), Some(conv.id));
        assert_eq!(fixture.store.list_blocks(conv.id)?.len(), 2);

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn new_thread_fork_before_first_and_second_user_turn_creates_unstranded_draft_branch()
    -> Result<(), DeleteTestError> {
        let mut fixture = TestManagerFixture::new("beamshift-branch-draft").await?;
        let pi = HarnessId::parse("pi")?;
        seed_pi_catalog(&fixture, &pi)?;
        let project_id = create_test_project(&fixture.store, "proj-draft", &fixture.dir.path)?;
        let (parent, ids) = fixture.store.create_conversation_with_blocks(
            &project_id,
            &[
                NewBlock::hidden(BlockPayload::ConversationConfig {
                    harness: pi.as_str().to_owned(),
                    model: String::from("pi-default"),
                    reasoning_effort: ReasoningEffort::Medium,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("first prompt"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("first reply"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("second prompt"),
                    queued_from: None,
                }),
            ],
        )?;

        let empty_branch = fork_project_conversation_continuation(
            &fixture.store,
            &fixture.harnesses,
            &fixture.runner,
            &fixture.pool,
            project_id.clone(),
            parent.id,
            ForkManagerContinuationRequest {
                kind: ForkManagerContinuationKind::NewThread {
                    up_to_block_id: None,
                    content: None,
                },
                harness: Some(pi.clone()),
                model: Some(String::from("pi-default")),
                reasoning_effort: Some(ReasoningEffortLevel::Medium),
            },
        )
        .await?;
        assert_eq!(try_recv_wake(&mut fixture), None);
        let empty_snap = load_conversation_response(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.harnesses,
            project_id.clone(),
            Some(empty_branch.conversation.id),
        )
        .await?;
        assert_eq!(
            empty_snap.blocks,
            [] as [beamshift_contracts::ManagerBlockDto; 0]
        );
        assert_eq!(empty_snap.recovery, None);

        let prefixed_branch = fork_project_conversation_continuation(
            &fixture.store,
            &fixture.harnesses,
            &fixture.runner,
            &fixture.pool,
            project_id.clone(),
            parent.id,
            ForkManagerContinuationRequest {
                kind: ForkManagerContinuationKind::NewThread {
                    up_to_block_id: Some(ids[2].as_i64()),
                    content: None,
                },
                harness: Some(pi),
                model: Some(String::from("pi-default")),
                reasoning_effort: Some(ReasoningEffortLevel::Medium),
            },
        )
        .await?;
        assert_eq!(try_recv_wake(&mut fixture), None);
        let prefixed_snap = load_conversation_response(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.harnesses,
            project_id,
            Some(prefixed_branch.conversation.id),
        )
        .await?;
        assert_eq!(prefixed_snap.blocks.len(), 2);
        assert_eq!(prefixed_snap.recovery, None);

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn recover_rejects_disabled_model_and_prefers_consent_error_under_allowlist()
    -> Result<(), DeleteTestError> {
        use beamshift_core::model_curation::{DiscoveredModelOverrideSpec, ModelCurationStore};

        let fixture = TestManagerFixture::new("beamshift-recover-curation").await?;
        let pi = HarnessId::parse("pi")?;
        let cc = HarnessId::parse("cc")?;
        seed_pi_catalog(&fixture, &pi)?;
        let project_id = create_test_project(&fixture.store, "proj-rec-cur", &fixture.dir.path)?;
        let (pi_conv, pi_ids) = fixture.store.create_conversation_with_blocks(
            &project_id,
            &[
                NewBlock::hidden(BlockPayload::ConversationConfig {
                    harness: pi.as_str().to_owned(),
                    model: String::from("pi-default"),
                    reasoning_effort: ReasoningEffort::Medium,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("retry me"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::TurnError {
                    message: String::from("transient error"),
                }),
            ],
        )?;
        let disabled =
            fixture
                .store
                .upsert_discovered_model_override(&DiscoveredModelOverrideSpec {
                    harness: pi.clone(),
                    model_id: String::from("pi-default"),
                    enabled: Some(false),
                    display_name: None,
                })?;
        assert!(disabled.is_explicitly_disabled(&pi, "pi-default"));

        let state = recover_state(&fixture);
        let pi_err = recover_project_conversation(
            &state,
            project_id.clone(),
            pi_conv.id,
            RecoverManagerTurnRequest {
                mode: RecoverManagerTurnMode::Retry,
                target_block_id: pi_ids[2].as_i64(),
            },
        )
        .await;
        assert!(matches!(
            pi_err,
            Err(ManagerApiError::InvalidSelection(
                crate::manager_catalog::CatalogSelectionError::ModelNotAllowed
            ))
        ));

        let strict = fixture.store.set_model_curation_enforce_allowlist(true)?;
        assert!(strict.enforce_allowlist);
        let (cc_conv, cc_ids) = fixture.store.create_conversation_with_blocks(
            &project_id,
            &[
                NewBlock::hidden(BlockPayload::ConversationConfig {
                    harness: cc.as_str().to_owned(),
                    model: String::from("claude-opus-4-6"),
                    reasoning_effort: ReasoningEffort::High,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("retry cc"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::TurnError {
                    message: String::from("failed"),
                }),
            ],
        )?;
        let cc_err = recover_project_conversation(
            &state,
            project_id,
            cc_conv.id,
            RecoverManagerTurnRequest {
                mode: RecoverManagerTurnMode::Retry,
                target_block_id: cc_ids[2].as_i64(),
            },
        )
        .await;
        assert!(matches!(
            cc_err,
            Err(ManagerApiError::HarnessConsentRequired { ref harness, .. }) if harness == &cc
        ));

        fixture.finish().await;
        Ok(())
    }
}
