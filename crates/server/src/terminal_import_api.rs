// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use beamshift_contracts::{
    HarnessId, ImportTerminalSessionRequest, ImportTerminalSessionResponse,
    TerminalSessionImportModeWire, TerminalSessionListResponse, TerminalSessionOriginWire,
    TerminalSessionPreviewResponse, TerminalSessionPreviewRoleWire, TerminalSessionPreviewTurnDto,
    TerminalSessionSummaryDto, normalize_auto_conversation_title, normalize_custom_model_slug,
};
use beamshift_core::access::Permission;
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::imported_terminal_session::{
    ImportTerminalSessionTx, ImportedTerminalSessionStore, TerminalSessionImportMode,
};
use beamshift_core::ledger::{
    BlockPayload, ConversationId, ConversationKind, LedgerStore, NewBlock, ReasoningEffort, Role,
    TitleSource,
};
use beamshift_core::manager_catalog::ManagerCatalogStore;
use beamshift_core::manager_session::HarnessSessionId;
use beamshift_core::project::{Project, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::worktree::{ProjectWorktree, WorktreeId, WorktreeStore};
use beamshift_harness::{
    DiscoveredTerminalSession, TerminalSessionDiscoveryEnv, TerminalSessionOrigin,
    TerminalSessionPreviewRole, TerminalSessionPreviewTurn, deduplicate_and_sort_sessions,
    is_valid_session_id, path_matches_targets,
};
use beamshift_store::SqliteStore;
use serde::Deserialize;
use tokio::task;
use tracing::{error, warn};

use crate::api::ApiError;
use crate::auth::AuthenticatedSession;
use crate::harness_policy::HarnessPolicy;
use crate::manager_vm::ConversationDirScope;
use crate::routes::ServerContext;

#[derive(Debug, Default, Deserialize)]
pub struct ListTerminalImportsQuery {
    #[serde(default)]
    pub worktree_id: Option<String>,
    #[serde(default)]
    pub harness: Option<String>,
    #[serde(default)]
    pub q: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct PreviewTerminalImportQuery {
    #[serde(default)]
    pub worktree_id: Option<String>,
}

pub async fn list_terminal_imports(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    AxumPath(project_id): AxumPath<String>,
    Query(query): Query<ListTerminalImportsQuery>,
) -> Result<Json<TerminalSessionListResponse>, ApiError> {
    let pid = ProjectId::new(project_id);
    session.require_project(Permission::ProjectVmUse, &pid)?;
    let env = TerminalSessionDiscoveryEnv::from_process_env();
    let response = list_terminal_imports_with_env(&context, pid, query, env).await?;
    Ok(Json(response))
}

async fn list_terminal_imports_with_env(
    context: &Arc<ServerContext>,
    project_id: ProjectId,
    query: ListTerminalImportsQuery,
    env: TerminalSessionDiscoveryEnv,
) -> Result<TerminalSessionListResponse, ApiError> {
    let harness_filter =
        parse_optional_harness_filter(&context.harnesses, query.harness.as_deref())?;
    let store = Arc::clone(&context.store);
    let harnesses = Arc::clone(&context.harnesses);
    let worktree_id = normalize_opt_str(query.worktree_id);
    let search_q = normalize_opt_str(query.q).map(|raw| raw.to_ascii_lowercase());

    task::spawn_blocking(move || {
        let project_scope =
            resolve_project_scan_paths(&store, &project_id, worktree_id.as_deref())?;
        let discovered = deduplicate_and_sort_sessions(harnesses.discover_terminal_sessions(
            &project_scope.scan_paths,
            &env,
            harness_filter.as_ref(),
        ));
        let native_sessions = load_native_harness_session_set(&store, &project_id)?;
        let imported_map = load_resumed_import_map(&store, &project_id)?;
        let mut sessions = Vec::with_capacity(discovered.len());
        for item in discovered {
            if native_sessions.contains(&(item.harness.clone(), item.session_id.clone())) {
                continue;
            }
            let dto = to_summary_dto(&harnesses, &item, &imported_map);
            if let Some(needle) = search_q.as_deref()
                && !matches_search(&dto, needle)
            {
                continue;
            }
            sessions.push(dto);
        }
        Ok(TerminalSessionListResponse { sessions })
    })
    .await
    .map_err(|err| {
        error!(error = %err, "terminal import list task failed");
        ApiError::internal("Failed to scan terminal sessions.")
    })?
}

pub async fn preview_terminal_import(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    AxumPath((project_id, raw_harness, session_id)): AxumPath<(String, String, String)>,
    Query(query): Query<PreviewTerminalImportQuery>,
) -> Result<Json<TerminalSessionPreviewResponse>, ApiError> {
    let pid = ProjectId::new(project_id);
    session.require_project(Permission::ProjectVmUse, &pid)?;
    let env = TerminalSessionDiscoveryEnv::from_process_env();
    let response =
        preview_terminal_import_with_env(&context, pid, &raw_harness, &session_id, query, env)
            .await?;
    Ok(Json(response))
}

async fn preview_terminal_import_with_env(
    context: &Arc<ServerContext>,
    project_id: ProjectId,
    raw_harness: &str,
    session_id: &str,
    query: PreviewTerminalImportQuery,
    env: TerminalSessionDiscoveryEnv,
) -> Result<TerminalSessionPreviewResponse, ApiError> {
    let harness = parse_registered_harness(&context.harnesses, raw_harness)?;
    if !is_valid_session_id(session_id) {
        return Err(ApiError::bad_request(
            "invalid_session_id",
            "Session identifier contains invalid characters.",
        ));
    }
    let store = Arc::clone(&context.store);
    let harnesses = Arc::clone(&context.harnesses);
    let worktree_id = normalize_opt_str(query.worktree_id);
    let session_id = session_id.to_owned();

    task::spawn_blocking(move || {
        let project_scope =
            resolve_project_scan_paths(&store, &project_id, worktree_id.as_deref())?;
        let native_sessions = load_native_harness_session_set(&store, &project_id)?;
        if native_sessions.contains(&(harness.clone(), session_id.clone())) {
            return Err(ApiError::not_found(
                "terminal_session_not_found",
                "Terminal session was not found for this project.",
            ));
        }
        let Some(found) =
            harnesses.find_terminal_session(&harness, &project_scope.scan_paths, &session_id, &env)
        else {
            return Err(ApiError::not_found(
                "terminal_session_not_found",
                "Terminal session was not found for this project.",
            ));
        };
        let transcript = harnesses
            .read_terminal_session_transcript(&found)
            .map_err(|err| {
                warn!(
                    error = &err as &dyn Error,
                    "failed to read terminal session transcript"
                );
                ApiError::internal("Failed to read session transcript.")
            })?;
        let imported_map = load_resumed_import_map(&store, &project_id)?;
        let session_dto = to_summary_dto(&harnesses, &transcript.session, &imported_map);
        let turns = transcript.turns.into_iter().map(to_turn_dto).collect();
        Ok(TerminalSessionPreviewResponse {
            session: session_dto,
            turns,
            truncated: transcript.truncated,
        })
    })
    .await
    .map_err(|err| {
        error!(error = %err, "terminal import preview task failed");
        ApiError::internal("Failed to preview terminal session.")
    })?
}

pub async fn import_terminal_session(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    AxumPath(project_id): AxumPath<String>,
    Json(payload): Json<ImportTerminalSessionRequest>,
) -> Result<(StatusCode, Json<ImportTerminalSessionResponse>), ApiError> {
    let pid = ProjectId::new(project_id);
    session.require_project(Permission::ProjectVmUse, &pid)?;
    let env = TerminalSessionDiscoveryEnv::from_process_env();
    let result = import_terminal_session_with_env(&context, pid, payload, env).await?;
    context
        .manager_vms
        .record_conversation_access_binding(
            ConversationId::new(result.1.0.conversation_id),
            session.session.role_id,
            Some(session.session.link_id),
        )
        .await;
    Ok(result)
}

fn validate_import_request(
    harnesses: &HarnessPolicy,
    payload: &ImportTerminalSessionRequest,
) -> Result<TerminalSessionImportMode, ApiError> {
    if !harnesses.is_registered(&payload.harness) {
        return Err(ApiError::bad_request(
            "unknown_harness",
            format!("Unsupported harness: {}.", payload.harness),
        ));
    }
    if !is_valid_session_id(&payload.session_id) {
        return Err(ApiError::bad_request(
            "invalid_session_id",
            "Session identifier contains invalid characters.",
        ));
    }
    match payload.mode {
        TerminalSessionImportModeWire::Resume => Ok(TerminalSessionImportMode::Resume),
        TerminalSessionImportModeWire::Fork => {
            if !harnesses
                .fork_support(&payload.harness)
                .supports_native_fork()
            {
                return Err(ApiError::bad_request(
                    "fork_unsupported",
                    format!(
                        "{} does not support forking imported sessions.",
                        harnesses.display_name(&payload.harness)
                    ),
                ));
            }
            Ok(TerminalSessionImportMode::Fork)
        }
        TerminalSessionImportModeWire::Unknown => Err(ApiError::bad_request(
            "invalid_import_mode",
            "Import mode must be resume or fork.",
        )),
    }
}

struct ImportTxRequest {
    project_id: ProjectId,
    harness: HarnessId,
    session_id: String,
    import_mode: TerminalSessionImportMode,
    requested_worktree_id: Option<String>,
}

fn persist_imported_session_tx(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    req: ImportTxRequest,
    env: &TerminalSessionDiscoveryEnv,
) -> Result<
    (
        beamshift_core::imported_terminal_session::ImportedConversationOutcome,
        DiscoveredTerminalSession,
        Option<String>,
    ),
    ApiError,
> {
    if !harnesses
        .is_harness_allowed(store, &req.harness)
        .map_err(ApiError::from_store)?
    {
        return Err(ApiError::forbidden(
            "harness_consent_required",
            format!(
                "{} ({}) requires consent before use.",
                harnesses.display_name(&req.harness),
                req.harness
            ),
        ));
    }
    let project_scope =
        resolve_project_scan_paths(store, &req.project_id, req.requested_worktree_id.as_deref())?;
    let native_sessions = load_native_harness_session_set(store, &req.project_id)?;
    if native_sessions.contains(&(req.harness.clone(), req.session_id.clone())) {
        return Err(ApiError::not_found(
            "terminal_session_not_found",
            "Terminal session was not found for this project.",
        ));
    }
    let Some(found) = harnesses.find_terminal_session(
        &req.harness,
        &project_scope.scan_paths,
        &req.session_id,
        env,
    ) else {
        return Err(ApiError::not_found(
            "terminal_session_not_found",
            "Terminal session was not found for this project.",
        ));
    };

    let transcript = harnesses
        .read_terminal_session_transcript(&found)
        .map_err(|err| {
            warn!(
                error = &err as &dyn Error,
                session_id = %found.session_id,
                "failed to read transcript preview during import"
            );
            ApiError::internal("Failed to read session transcript.")
        })?;

    let resolved_worktree_id = resolve_import_worktree_id(
        &project_scope.project,
        &project_scope.worktrees,
        req.requested_worktree_id.as_deref(),
        transcript.session.cwd.as_deref(),
    )?;
    let model_and_effort =
        resolve_import_model_and_effort(store, &req.harness, transcript.session.model.as_deref())?;
    let title = transcript
        .session
        .title
        .as_deref()
        .and_then(|raw| normalize_auto_conversation_title(raw).ok());
    let initial_blocks = build_initial_import_blocks(
        &req.harness,
        model_and_effort,
        title.as_deref(),
        &transcript.turns,
    );
    let source_root = transcript
        .session
        .source_root
        .to_str()
        .ok_or_else(|| ApiError::internal("Session store path is not valid UTF-8."))?
        .to_owned();
    let imported_turn_count = u32::try_from(transcript.turns.len()).unwrap_or(u32::MAX);

    let outcome = store
        .import_terminal_session_conversation(&ImportTerminalSessionTx {
            project_id: req.project_id,
            worktree_id: resolved_worktree_id,
            harness: req.harness,
            source_session_id: HarnessSessionId::new(req.session_id),
            import_mode: req.import_mode,
            source_root,
            history_truncated: transcript.truncated,
            imported_turn_count,
            initial_blocks,
        })
        .map_err(ApiError::from_store)?;

    Ok((outcome, transcript.session, title))
}

async fn seed_and_record_import_fork(
    context: &Arc<ServerContext>,
    project_id: &ProjectId,
    conv_id: ConversationId,
    discovered_session: DiscoveredTerminalSession,
) -> Result<(), ApiError> {
    let conv_session_dir = context.manager_vms.session_dir(conv_id);
    let harnesses = Arc::clone(&context.harnesses);
    let fork_dir_result = task::spawn_blocking(move || {
        harnesses.prepare_imported_session_fork(&discovered_session, &conv_session_dir)
    })
    .await;
    let isolated_root = match fork_dir_result {
        Ok(Ok(path)) => path,
        Ok(Err(err)) => {
            warn!(
                conversation_id = conv_id.as_i64(),
                error = &err as &dyn Error,
                "failed to seed isolated fork state; rolling back imported conversation"
            );
            rollback_imported_conversation(context, project_id, conv_id).await;
            return Err(ApiError::internal(
                "Failed to prepare isolated session copy for fork.",
            ));
        }
        Err(err) => {
            error!(
                conversation_id = conv_id.as_i64(),
                error = %err,
                "fork preparation task failed; rolling back imported conversation"
            );
            rollback_imported_conversation(context, project_id, conv_id).await;
            return Err(ApiError::internal(
                "Failed to prepare isolated session copy for fork.",
            ));
        }
    };

    let Some(isolated_str) = isolated_root.to_str().map(str::to_owned) else {
        rollback_imported_conversation(context, project_id, conv_id).await;
        return Err(ApiError::internal("Prepared fork path is not valid UTF-8."));
    };
    let store = Arc::clone(&context.store);
    let update_res = task::spawn_blocking(move || {
        store.update_imported_terminal_session_source_root(conv_id, &isolated_str)
    })
    .await;
    match update_res {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => {
            warn!(
                conversation_id = conv_id.as_i64(),
                error = &err as &dyn Error,
                "failed to persist fork source_root; rolling back"
            );
            rollback_imported_conversation(context, project_id, conv_id).await;
            Err(ApiError::from_store(err))
        }
        Err(err) => {
            error!(
                conversation_id = conv_id.as_i64(),
                error = %err,
                "fork source_root update task failed; rolling back"
            );
            rollback_imported_conversation(context, project_id, conv_id).await;
            Err(ApiError::internal("Failed to record forked session path."))
        }
    }
}

async fn import_terminal_session_with_env(
    context: &Arc<ServerContext>,
    project_id: ProjectId,
    payload: ImportTerminalSessionRequest,
    env: TerminalSessionDiscoveryEnv,
) -> Result<(StatusCode, Json<ImportTerminalSessionResponse>), ApiError> {
    let import_mode = validate_import_request(&context.harnesses, &payload)?;
    let lifecycle_guard = context.project_lifecycle_lock.lock().await;
    let store = Arc::clone(&context.store);
    let harnesses = Arc::clone(&context.harnesses);
    let req = ImportTxRequest {
        project_id: project_id.clone(),
        harness: payload.harness,
        session_id: payload.session_id,
        import_mode,
        requested_worktree_id: normalize_opt_str(payload.worktree_id),
    };

    let (outcome, discovered_session, title) =
        task::spawn_blocking(move || persist_imported_session_tx(&store, &harnesses, req, &env))
            .await
            .map_err(|err| {
                error!(error = %err, "terminal import task failed");
                ApiError::internal("Failed to import terminal session.")
            })??;

    let conv_id = outcome.conversation.id;
    if import_mode == TerminalSessionImportMode::Fork && !outcome.reused_existing {
        let fork_res =
            seed_and_record_import_fork(context, &project_id, conv_id, discovered_session).await;
        if let Err(err) = fork_res {
            drop(lifecycle_guard);
            return Err(err);
        }
    }
    drop(lifecycle_guard);

    if !outcome.reused_existing {
        context
            .bus
            .push(ChangeSignal::for_project(ChangeTopic::Ledger, project_id));
    }

    let status = if outcome.reused_existing {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    Ok((
        status,
        Json(ImportTerminalSessionResponse {
            conversation_id: conv_id.as_i64(),
            harness: outcome.record.harness,
            mode: match outcome.record.import_mode {
                TerminalSessionImportMode::Resume => TerminalSessionImportModeWire::Resume,
                TerminalSessionImportMode::Fork => TerminalSessionImportModeWire::Fork,
            },
            source_session_id: outcome.record.source_session_id.into_inner(),
            title,
        }),
    ))
}

async fn rollback_imported_conversation(
    context: &Arc<ServerContext>,
    project_id: &ProjectId,
    conv_id: beamshift_core::ledger::ConversationId,
) {
    let store = Arc::clone(&context.store);
    let pid = project_id.clone();
    match task::spawn_blocking(move || {
        store.delete_conversation_by_kind(&pid, ConversationKind::Coding, conv_id)
    })
    .await
    {
        Ok(Ok(_)) => {}
        Ok(Err(err)) => {
            warn!(
                conversation_id = conv_id.as_i64(),
                error = &err as &dyn Error,
                "failed to roll back imported conversation in store"
            );
        }
        Err(err) => {
            warn!(
                conversation_id = conv_id.as_i64(),
                error = %err,
                "rollback imported conversation task failed"
            );
        }
    }
    if let Err(err) = context
        .manager_vms
        .remove_conversation_dirs(conv_id, ConversationDirScope::All)
        .await
    {
        warn!(
            conversation_id = conv_id.as_i64(),
            error = %err,
            "failed to remove directories while rolling back imported conversation"
        );
    }
}

struct ProjectScanScope {
    project: Project,
    worktrees: Vec<ProjectWorktree>,
    scan_paths: Vec<PathBuf>,
}

fn resolve_project_scan_paths(
    store: &SqliteStore,
    project_id: &ProjectId,
    requested_worktree_id: Option<&str>,
) -> Result<ProjectScanScope, ApiError> {
    let Some(project) = store
        .get_project(project_id)
        .map_err(ApiError::from_store)?
    else {
        return Err(ApiError::not_found(
            "project_not_found",
            "Project not found.",
        ));
    };
    match project.source_kind {
        ProjectSourceKind::Local => {
            if requested_worktree_id.is_some() {
                return Err(ApiError::bad_request(
                    "worktree_not_supported",
                    "Local projects do not use managed worktrees.",
                ));
            }
            let scan_paths = vec![PathBuf::from(&project.root_path)];
            Ok(ProjectScanScope {
                project,
                worktrees: Vec::new(),
                scan_paths,
            })
        }
        ProjectSourceKind::ManagedGit => {
            let worktrees = store
                .list_worktrees(project_id)
                .map_err(ApiError::from_store)?;
            let scan_paths = if let Some(wt_id) = requested_worktree_id {
                let Some(found) = worktrees.iter().find(|wt| wt.id.as_str() == wt_id) else {
                    return Err(ApiError::not_found(
                        "worktree_not_found",
                        "Worktree not found for this project.",
                    ));
                };
                vec![PathBuf::from(&found.path)]
            } else {
                worktrees.iter().map(|wt| PathBuf::from(&wt.path)).collect()
            };
            Ok(ProjectScanScope {
                project,
                worktrees,
                scan_paths,
            })
        }
    }
}

fn resolve_import_worktree_id(
    project: &Project,
    worktrees: &[ProjectWorktree],
    requested_worktree_id: Option<&str>,
    session_cwd: Option<&str>,
) -> Result<Option<WorktreeId>, ApiError> {
    if project.source_kind == ProjectSourceKind::Local {
        return Ok(None);
    }
    if let Some(wt_id) = requested_worktree_id {
        let Some(found) = worktrees.iter().find(|wt| wt.id.as_str() == wt_id) else {
            return Err(ApiError::not_found(
                "worktree_not_found",
                "Worktree not found for this project.",
            ));
        };
        return Ok(Some(found.id.clone()));
    }
    if let Some(cwd) = session_cwd
        && let Some(matched) = worktrees
            .iter()
            .find(|wt| path_matches_targets(cwd, &[PathBuf::from(&wt.path)]))
    {
        return Ok(Some(matched.id.clone()));
    }
    let fallback = worktrees
        .iter()
        .find(|wt| wt.is_primary)
        .or_else(|| worktrees.first())
        .map(|wt| wt.id.clone());
    Ok(fallback)
}

fn resolve_import_model_and_effort(
    store: &SqliteStore,
    harness: &HarnessId,
    discovered_model: Option<&str>,
) -> Result<Option<(String, ReasoningEffort)>, ApiError> {
    let catalog_models = store.list_catalog_models().map_err(ApiError::from_store)?;
    let harness_models: Vec<_> = catalog_models
        .into_iter()
        .filter(|model| model.harness == *harness)
        .collect();

    if let Some(raw_model) = discovered_model {
        if let Some(matched) = harness_models.iter().find(|m| m.id == raw_model) {
            return Ok(Some((matched.id.clone(), matched.default_effort)));
        }
        if let Some(slug) = normalize_custom_model_slug(raw_model) {
            return Ok(Some((slug.to_owned(), ReasoningEffort::Medium)));
        }
    }
    Ok(harness_models
        .first()
        .map(|first| (first.id.clone(), first.default_effort)))
}

fn build_initial_import_blocks(
    harness: &HarnessId,
    model_and_effort: Option<(String, ReasoningEffort)>,
    title: Option<&str>,
    turns: &[TerminalSessionPreviewTurn],
) -> Vec<NewBlock> {
    let mut blocks = Vec::with_capacity(turns.len() + 2);
    if let Some((model, effort)) = model_and_effort {
        blocks.push(NewBlock::hidden(BlockPayload::ConversationConfig {
            harness: harness.as_str().to_owned(),
            model,
            reasoning_effort: effort,
        }));
    }
    if let Some(clean_title) = title.filter(|t| !t.trim().is_empty()) {
        blocks.push(NewBlock::hidden(BlockPayload::Title {
            title: clean_title.to_owned(),
            source: TitleSource::Auto,
            source_block_id: None,
        }));
    }
    for turn in turns {
        let role = match turn.role {
            TerminalSessionPreviewRole::User => Role::User,
            TerminalSessionPreviewRole::Assistant => Role::Assistant,
        };
        blocks.push(NewBlock::visible(BlockPayload::Text {
            role,
            content: turn.text.clone(),
            queued_from: None,
        }));
    }
    blocks
}

fn load_native_harness_session_set(
    store: &SqliteStore,
    project_id: &ProjectId,
) -> Result<HashSet<(HarnessId, String)>, ApiError> {
    let records = store
        .list_native_harness_sessions_for_project(project_id)
        .map_err(ApiError::from_store)?;
    Ok(records
        .into_iter()
        .map(|(harness, session_id)| (harness, session_id.into_inner()))
        .collect())
}

fn load_resumed_import_map(
    store: &SqliteStore,
    project_id: &ProjectId,
) -> Result<HashMap<(HarnessId, String), i64>, ApiError> {
    let records = store
        .list_imported_terminal_sessions_for_project(project_id)
        .map_err(ApiError::from_store)?;
    Ok(records
        .into_iter()
        .filter(|record| record.import_mode == TerminalSessionImportMode::Resume)
        .rev()
        .map(|record| {
            (
                (record.harness, record.source_session_id.into_inner()),
                record.conversation_id.as_i64(),
            )
        })
        .collect())
}

fn to_summary_dto(
    harnesses: &HarnessPolicy,
    item: &DiscoveredTerminalSession,
    imported_map: &HashMap<(HarnessId, String), i64>,
) -> TerminalSessionSummaryDto {
    let imported_conversation_id = imported_map
        .get(&(item.harness.clone(), item.session_id.clone()))
        .copied();
    let origin = match item.origin {
        TerminalSessionOrigin::AgenticVmProjectState => {
            TerminalSessionOriginWire::AgenticVmProjectState
        }
        TerminalSessionOrigin::HostStore => TerminalSessionOriginWire::HostStore,
    };
    TerminalSessionSummaryDto {
        harness: item.harness.clone(),
        harness_label: harnesses.short_label(&item.harness).to_owned(),
        session_id: item.session_id.clone(),
        title: item.title.clone(),
        model: item.model.clone(),
        git_branch: item.git_branch.clone(),
        cwd: item.cwd.clone(),
        updated_at_ms: item.updated_at_ms,
        turn_count: item.turn_count,
        origin,
        imported_conversation_id,
        supports_fork: harnesses.fork_support(&item.harness).supports_native_fork(),
    }
}

fn to_turn_dto(turn: TerminalSessionPreviewTurn) -> TerminalSessionPreviewTurnDto {
    TerminalSessionPreviewTurnDto {
        role: match turn.role {
            TerminalSessionPreviewRole::User => TerminalSessionPreviewRoleWire::User,
            TerminalSessionPreviewRole::Assistant => TerminalSessionPreviewRoleWire::Assistant,
        },
        text: turn.text,
        timestamp_ms: turn.timestamp_ms,
    }
}

fn matches_search(dto: &TerminalSessionSummaryDto, needle_lower: &str) -> bool {
    let haystack_match = |value: Option<&str>| {
        value.is_some_and(|text| text.to_ascii_lowercase().contains(needle_lower))
    };
    dto.session_id.to_ascii_lowercase().contains(needle_lower)
        || dto
            .harness
            .as_str()
            .to_ascii_lowercase()
            .contains(needle_lower)
        || dto
            .harness_label
            .to_ascii_lowercase()
            .contains(needle_lower)
        || haystack_match(dto.title.as_deref())
        || haystack_match(dto.git_branch.as_deref())
        || haystack_match(dto.model.as_deref())
}

fn parse_optional_harness_filter(
    harnesses: &HarnessPolicy,
    raw: Option<&str>,
) -> Result<Option<HarnessId>, ApiError> {
    let Some(trimmed) = raw.map(str::trim).filter(|val| !val.is_empty()) else {
        return Ok(None);
    };
    parse_registered_harness(harnesses, trimmed).map(Some)
}

fn parse_registered_harness(harnesses: &HarnessPolicy, raw: &str) -> Result<HarnessId, ApiError> {
    let parsed = HarnessId::parse(raw.trim()).map_err(|_| {
        ApiError::bad_request("unknown_harness", format!("Unsupported harness: {raw}."))
    })?;
    if !harnesses.is_registered(&parsed) {
        return Err(ApiError::bad_request(
            "unknown_harness",
            format!("Unsupported harness: {parsed}."),
        ));
    }
    Ok(parsed)
}

fn normalize_opt_str(raw: Option<String>) -> Option<String> {
    raw.and_then(|value| {
        let trimmed = value.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;

    use axum::Json;
    use axum::http::StatusCode;
    use beamshift_contracts::{
        HarnessId, ImportTerminalSessionRequest, TerminalSessionImportModeWire,
    };
    use beamshift_core::imported_terminal_session::ImportedTerminalSessionStore;
    use beamshift_core::ledger::{ConversationId, LedgerStore};
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use beamshift_harness::{HarnessManifest, TerminalSessionDiscoveryEnv};

    use super::{
        ListTerminalImportsQuery, PreviewTerminalImportQuery, import_terminal_session_with_env,
        list_terminal_imports_with_env, preview_terminal_import_with_env,
    };
    use crate::api::tests::{ApiTestError, StopVmRouteFixture};
    use crate::harness_policy::HarnessPolicy;

    fn write_claude_fixture(
        home: &Path,
        project_path: &Path,
        session_id: &str,
        prompt: &str,
        reply: &str,
        ts: &str,
    ) -> Result<(), ApiTestError> {
        let project_str = project_path.to_string_lossy();
        let slug: String = project_str
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let dir = home.join(".claude/projects").join(slug);
        fs::create_dir_all(&dir)?;
        let content = format!(
            "{{\"type\":\"user\",\"sessionId\":\"{session_id}\",\"gitBranch\":\"feat/import\",\"cwd\":\"{project_str}\",\"timestamp\":\"{ts}\",\"message\":{{\"role\":\"user\",\"content\":\"{prompt}\"}}}}\n\
             {{\"type\":\"assistant\",\"sessionId\":\"{session_id}\",\"timestamp\":\"{ts}\",\"message\":{{\"role\":\"assistant\",\"model\":\"claude-opus-5-5\",\"content\":[{{\"type\":\"text\",\"text\":\"{reply}\"}}]}}}}\n"
        );
        fs::write(dir.join(format!("{session_id}.jsonl")), content)?;
        Ok(())
    }

    async fn build_real_harnesses_fixture(
        prefix: &str,
    ) -> Result<StopVmRouteFixture, ApiTestError> {
        let packages = BTreeMap::from([
            (String::from("pi-coding-agent"), false),
            (String::from("claude-code"), false),
            (String::from("antigravity-cli"), false),
            (String::from("codex"), false),
        ]);
        let manifest = HarnessManifest::from_nonfree_flags(BTreeMap::new(), packages);
        let layer = Arc::new(beamshift_harnesses::load_harness_layer(manifest)?);
        let harnesses = Arc::new(HarnessPolicy::new(layer));
        let (fixture, defer_signal) =
            StopVmRouteFixture::new_with_harnesses(prefix, harnesses).await?;
        drop(defer_signal);
        Ok(fixture)
    }

    async fn setup_two_project_import_fixture(
        prefix: &str,
    ) -> Result<(StopVmRouteFixture, ProjectId, TerminalSessionDiscoveryEnv), ApiTestError> {
        let fixture = build_real_harnesses_fixture(prefix).await?;
        let home = fixture.dir.path.join("fake-home");
        let alpha_dir = fixture.dir.path.join("project-alpha");
        let beta_dir = fixture.dir.path.join("project-beta");
        fs::create_dir_all(&alpha_dir)?;
        fs::create_dir_all(&beta_dir)?;

        let alpha_id = ProjectId::new("proj-alpha");
        let beta_id = ProjectId::new("proj-beta");
        let created_alpha = fixture.context.store.create_project(&NewProject {
            id: alpha_id.clone(),
            name: String::from("Project Alpha"),
            root_path: alpha_dir.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(created_alpha.id, alpha_id);
        let created_beta = fixture.context.store.create_project(&NewProject {
            id: beta_id.clone(),
            name: String::from("Project Beta"),
            root_path: beta_dir.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(created_beta.id, beta_id);

        write_claude_fixture(
            &home,
            &alpha_dir,
            "cc-alpha",
            "Refactor CSS primitives",
            "Done refactoring.",
            "2026-12-21T09:00:00Z",
        )?;
        write_claude_fixture(
            &home,
            &beta_dir,
            "cc-secret-beta",
            "Secret project beta prompt",
            "Secret reply.",
            "2026-12-21T10:00:00Z",
        )?;

        let env = TerminalSessionDiscoveryEnv::isolated(
            Some(home),
            Some(fixture.dir.path.join("state")),
            BTreeMap::from([
                (
                    String::from("CODEX_HOME"),
                    fixture
                        .dir
                        .path
                        .join("codex")
                        .to_string_lossy()
                        .into_owned(),
                ),
                (
                    String::from("PI_CODING_AGENT_DIR"),
                    fixture.dir.path.join("pi").to_string_lossy().into_owned(),
                ),
            ]),
        );
        Ok((fixture, alpha_id, env))
    }

    #[tokio::test]
    async fn terminal_import_list_preview_and_security_rejections() -> Result<(), ApiTestError> {
        let (fixture, alpha_id, env) =
            setup_two_project_import_fixture("beamshift-terminal-import-list").await?;

        let listed = list_terminal_imports_with_env(
            &fixture.context,
            alpha_id.clone(),
            ListTerminalImportsQuery::default(),
            env.clone(),
        )
        .await?;
        assert_eq!(listed.sessions.len(), 1);
        assert_eq!(listed.sessions[0].session_id, "cc-alpha");
        assert_eq!(listed.sessions[0].imported_conversation_id, None);

        let traversal_err = preview_terminal_import_with_env(
            &fixture.context,
            alpha_id.clone(),
            "cc",
            "../cc-secret-beta",
            PreviewTerminalImportQuery::default(),
            env.clone(),
        )
        .await;
        assert!(traversal_err.is_err_and(|err| err.error_code() == "invalid_session_id"));

        let cross_proj_err = preview_terminal_import_with_env(
            &fixture.context,
            alpha_id.clone(),
            "cc",
            "cc-secret-beta",
            PreviewTerminalImportQuery::default(),
            env.clone(),
        )
        .await;
        assert!(cross_proj_err.is_err_and(|err| err.error_code() == "terminal_session_not_found"));

        let preview = preview_terminal_import_with_env(
            &fixture.context,
            alpha_id,
            "cc",
            "cc-alpha",
            PreviewTerminalImportQuery::default(),
            env,
        )
        .await?;
        assert_eq!(preview.turns.len(), 2);
        assert_eq!(preview.turns[0].text, "Refactor CSS primitives");

        fixture.shutdown_context().await;
        Ok(())
    }

    #[tokio::test]
    async fn terminal_import_resume_idempotency_and_fork() -> Result<(), ApiTestError> {
        let (fixture, alpha_id, env) =
            setup_two_project_import_fixture("beamshift-terminal-import-exec").await?;
        let cc = HarnessId::parse("cc")?;

        let (status1, Json(resumed1)) = import_terminal_session_with_env(
            &fixture.context,
            alpha_id.clone(),
            ImportTerminalSessionRequest {
                harness: cc.clone(),
                session_id: String::from("cc-alpha"),
                mode: TerminalSessionImportModeWire::Resume,
                worktree_id: None,
            },
            env.clone(),
        )
        .await?;
        assert_eq!(status1, StatusCode::CREATED);
        let blocks = fixture
            .context
            .store
            .list_blocks(ConversationId::new(resumed1.conversation_id))?;
        assert!(blocks.len() >= 4);

        let (status2, Json(resumed2)) = import_terminal_session_with_env(
            &fixture.context,
            alpha_id.clone(),
            ImportTerminalSessionRequest {
                harness: cc.clone(),
                session_id: String::from("cc-alpha"),
                mode: TerminalSessionImportModeWire::Resume,
                worktree_id: None,
            },
            env.clone(),
        )
        .await?;
        assert_eq!(status2, StatusCode::OK);
        assert_eq!(resumed2.conversation_id, resumed1.conversation_id);

        let listed_after = list_terminal_imports_with_env(
            &fixture.context,
            alpha_id.clone(),
            ListTerminalImportsQuery::default(),
            env.clone(),
        )
        .await?;
        assert_eq!(
            listed_after.sessions[0].imported_conversation_id,
            Some(resumed1.conversation_id)
        );

        let (fork_status, Json(forked)) = import_terminal_session_with_env(
            &fixture.context,
            alpha_id,
            ImportTerminalSessionRequest {
                harness: cc,
                session_id: String::from("cc-alpha"),
                mode: TerminalSessionImportModeWire::Fork,
                worktree_id: None,
            },
            env,
        )
        .await?;
        assert_eq!(fork_status, StatusCode::CREATED);
        assert_ne!(forked.conversation_id, resumed1.conversation_id);
        let fork_record = fixture
            .context
            .store
            .get_imported_terminal_session(ConversationId::new(forked.conversation_id))?
            .ok_or_else(|| {
                ApiTestError::Store(beamshift_store::StoreError::ProjectNotFound {
                    id: String::from("missing-fork-record"),
                })
            })?;
        assert!(fork_record.pending_fork);
        assert!(
            Path::new(&fork_record.source_root)
                .join("cc-alpha.jsonl")
                .is_file()
        );

        fixture.shutdown_context().await;
        Ok(())
    }

    fn seed_native_coding_session(
        fixture: &StopVmRouteFixture,
        project_id: &ProjectId,
        harness: &HarnessId,
        session_id: &str,
    ) -> Result<(), ApiTestError> {
        use beamshift_core::manager_session::{HarnessSessionId, ManagerSessionStore};

        let home = fixture.dir.path.join("fake-home");
        let alpha_dir = fixture.dir.path.join("project-alpha");
        write_claude_fixture(
            &home,
            &alpha_dir,
            session_id,
            "Native Beamshift coding prompt",
            "Native reply.",
            "2026-12-21T11:00:00Z",
        )?;
        let native_conv = fixture.context.store.create_conversation_for_kind(
            project_id,
            beamshift_core::ledger::ConversationKind::Coding,
            None,
        )?;
        let session = fixture.context.store.upsert_manager_session(
            native_conv.id,
            harness,
            Some(&HarnessSessionId::new(session_id)),
            None,
        )?;
        assert_eq!(session.conversation_id, native_conv.id);
        Ok(())
    }

    #[tokio::test]
    async fn terminal_import_excludes_native_beamshift_coding_sessions() -> Result<(), ApiTestError>
    {
        let (fixture, alpha_id, env) = setup_two_project_import_fixture("bs-ti-native").await?;
        let cc = HarnessId::parse("cc")?;
        seed_native_coding_session(&fixture, &alpha_id, &cc, "cc-native-coding")?;

        let listed = list_terminal_imports_with_env(
            &fixture.context,
            alpha_id.clone(),
            ListTerminalImportsQuery::default(),
            env.clone(),
        )
        .await?;
        assert_eq!(listed.sessions.len(), 1);
        assert_eq!(listed.sessions[0].session_id, "cc-alpha");

        let preview_native = preview_terminal_import_with_env(
            &fixture.context,
            alpha_id.clone(),
            "cc",
            "cc-native-coding",
            PreviewTerminalImportQuery::default(),
            env.clone(),
        )
        .await;
        assert!(preview_native.is_err_and(|err| err.error_code() == "terminal_session_not_found"));

        for mode in [
            TerminalSessionImportModeWire::Resume,
            TerminalSessionImportModeWire::Fork,
        ] {
            let import_native = import_terminal_session_with_env(
                &fixture.context,
                alpha_id.clone(),
                ImportTerminalSessionRequest {
                    harness: cc.clone(),
                    session_id: String::from("cc-native-coding"),
                    mode,
                    worktree_id: None,
                },
                env.clone(),
            )
            .await;
            assert!(
                import_native.is_err_and(|err| err.error_code() == "terminal_session_not_found")
            );
        }

        let (status, Json(resumed)) = import_terminal_session_with_env(
            &fixture.context,
            alpha_id.clone(),
            ImportTerminalSessionRequest {
                harness: cc,
                session_id: String::from("cc-alpha"),
                mode: TerminalSessionImportModeWire::Resume,
                worktree_id: None,
            },
            env.clone(),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED);

        let listed_after = list_terminal_imports_with_env(
            &fixture.context,
            alpha_id.clone(),
            ListTerminalImportsQuery::default(),
            env.clone(),
        )
        .await?;
        assert_eq!(listed_after.sessions.len(), 1);
        assert_eq!(
            listed_after.sessions[0].imported_conversation_id,
            Some(resumed.conversation_id)
        );

        let preview_imported = preview_terminal_import_with_env(
            &fixture.context,
            alpha_id,
            "cc",
            "cc-alpha",
            PreviewTerminalImportQuery::default(),
            env,
        )
        .await?;
        assert_eq!(
            preview_imported.session.imported_conversation_id,
            Some(resumed.conversation_id)
        );

        fixture.shutdown_context().await;
        Ok(())
    }
}
