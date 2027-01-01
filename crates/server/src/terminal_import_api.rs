// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet, VecDeque};
use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;

use crate::manager_catalog::load_catalog_curation_data;
use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use beamshift_contracts::{
    HarnessId, ImportTerminalSessionRequest, ImportTerminalSessionResponse, ReasoningEffortLevel,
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
    BlockPayload, BlockRef, ConversationId, ConversationKind, LedgerStore, NewBlock,
    ReasoningEffort, RenderVersion, Role, StatusKind, TitleSource,
};
use beamshift_core::manager_catalog::CatalogModel;
use beamshift_core::manager_session::HarnessSessionId;
use beamshift_core::project::{Project, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::worktree::{ProjectWorktree, WorktreeId, WorktreeStore};
use beamshift_harness::{
    DiscoveredTerminalSession, TerminalSessionDiscoveryEnv, TerminalSessionImportBlock,
    TerminalSessionOrigin, TerminalSessionPreviewRole, TerminalSessionPreviewTurn,
    deduplicate_and_sort_sessions, is_valid_session_id, parse_effort_token, path_matches_targets,
};
use beamshift_store::SqliteStore;
use serde::Deserialize;
use tokio::task;
use tracing::{error, warn};

use crate::api::ApiError;
use crate::auth::AuthenticatedSession;
use crate::harness_policy::HarnessPolicy;
use crate::manager_catalog::wire_to_effort;
use crate::manager_runner::static_system_prompt_block_for_kind;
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
    let model_and_effort = resolve_import_model_and_effort(
        store,
        &req.harness,
        transcript.session.model.as_deref(),
        transcript.session.reasoning_effort,
    )?;
    let title = transcript
        .session
        .title
        .as_deref()
        .and_then(|raw| normalize_auto_conversation_title(raw).ok());
    let initial_blocks = build_initial_import_blocks(
        ConversationKind::Coding,
        &req.harness,
        model_and_effort,
        title.as_deref(),
        &transcript.blocks,
        &transcript.turns,
    );
    let source_root = transcript
        .session
        .source_root
        .to_str()
        .ok_or_else(|| ApiError::internal("Session store path is not valid UTF-8."))?
        .to_owned();
    let imported_turn_count = u32::try_from(transcript.turns.len()).unwrap_or(u32::MAX);

    let in_tree = project_scope.project.source_kind == ProjectSourceKind::Local
        && resolved_worktree_id.is_none();
    let outcome = store
        .import_terminal_session_conversation(&ImportTerminalSessionTx {
            project_id: req.project_id,
            worktree_id: resolved_worktree_id,
            in_tree,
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
        .get_explicit_project(project_id)
        .map_err(ApiError::from_store)?
    else {
        return Err(ApiError::not_found(
            "project_not_found",
            "Project not found.",
        ));
    };
    let git_backed = crate::git_repos::resolve_project_worktree_backend(&project).is_some();
    if !git_backed {
        if requested_worktree_id.is_some() {
            return Err(ApiError::bad_request(
                "worktree_not_supported",
                "Worktrees require a Git-backed project.",
            ));
        }
        let scan_paths = vec![PathBuf::from(&project.root_path)];
        return Ok(ProjectScanScope {
            project,
            worktrees: Vec::new(),
            scan_paths,
        });
    }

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
        let mut paths: Vec<PathBuf> = worktrees.iter().map(|wt| PathBuf::from(&wt.path)).collect();
        if project.source_kind == ProjectSourceKind::Local {
            paths.push(PathBuf::from(&project.root_path));
        }
        paths
    };
    Ok(ProjectScanScope {
        project,
        worktrees,
        scan_paths,
    })
}

fn resolve_import_worktree_id(
    project: &Project,
    worktrees: &[ProjectWorktree],
    requested_worktree_id: Option<&str>,
    session_cwd: Option<&str>,
) -> Result<Option<WorktreeId>, ApiError> {
    let git_backed = crate::git_repos::resolve_project_worktree_backend(project).is_some();
    if !git_backed {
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
    if project.source_kind == ProjectSourceKind::Local {
        return Ok(None);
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
    discovered_effort: Option<ReasoningEffortLevel>,
) -> Result<Option<(String, ReasoningEffort)>, ApiError> {
    let data = load_catalog_curation_data(store).map_err(ApiError::from_store)?;
    let effective_harness_models: Vec<_> = data
        .effective
        .into_iter()
        .filter(|model| model.harness == *harness)
        .collect();
    let discovered_harness_models: Vec<_> = data
        .discovered
        .into_iter()
        .filter(|model| model.harness == *harness)
        .collect();
    resolve_import_model_and_effort_with_curation(
        harness,
        &effective_harness_models,
        &discovered_harness_models,
        &data.curation,
        discovered_model,
        discovered_effort,
    )
}

fn pick_catalog_effort(
    matched: &CatalogModel,
    preferred: Option<ReasoningEffort>,
    fallback: Option<ReasoningEffort>,
) -> ReasoningEffort {
    preferred
        .filter(|effort| matched.supported_efforts.contains(effort))
        .or_else(|| fallback.filter(|effort| matched.supported_efforts.contains(effort)))
        .unwrap_or(matched.default_effort)
}

fn find_catalog_model<'a>(
    harness_models: &'a [CatalogModel],
    candidate: &str,
) -> Option<&'a CatalogModel> {
    harness_models
        .iter()
        .find(|model| model.id == candidate)
        .or_else(|| {
            harness_models
                .iter()
                .find(|model| model.id.eq_ignore_ascii_case(candidate))
        })
}

fn match_model_or_effort_suffix<'a>(
    harness_models: &'a [CatalogModel],
    raw_model: &str,
    explicit_effort: Option<ReasoningEffort>,
) -> Option<(&'a CatalogModel, ReasoningEffort)> {
    if let Some(matched) = find_catalog_model(harness_models, raw_model) {
        return Some((matched, pick_catalog_effort(matched, explicit_effort, None)));
    }
    if let Some((base, suffix)) = raw_model.rsplit_once(['-', ':'])
        && !base.is_empty()
        && let Some(parsed_level) = parse_effort_token(suffix)
        && let Ok(parsed_effort) = wire_to_effort(parsed_level)
        && let Some(matched) = find_catalog_model(harness_models, base)
    {
        return Some((
            matched,
            pick_catalog_effort(matched, Some(parsed_effort), explicit_effort),
        ));
    }
    None
}

fn resolve_import_model_and_effort_with_curation(
    harness: &HarnessId,
    effective_harness_models: &[CatalogModel],
    discovered_harness_models: &[CatalogModel],
    curation: &beamshift_core::model_curation::ModelCurationConfig,
    discovered_model: Option<&str>,
    discovered_effort: Option<ReasoningEffortLevel>,
) -> Result<Option<(String, ReasoningEffort)>, ApiError> {
    let explicit_effort = discovered_effort.and_then(|level| wire_to_effort(level).ok());
    let mut preferred_effort = explicit_effort;
    let mut rejected_by_curation = false;

    if let Some(raw_model) = discovered_model
        .map(str::trim)
        .filter(|model| !model.is_empty())
    {
        if let Some((matched, effort)) =
            match_model_or_effort_suffix(effective_harness_models, raw_model, explicit_effort)
        {
            return Ok(Some((matched.id.clone(), effort)));
        }

        if let Some((_, parsed_effort)) =
            match_model_or_effort_suffix(discovered_harness_models, raw_model, explicit_effort)
        {
            preferred_effort = Some(parsed_effort);
            rejected_by_curation = true;
        } else if let Some(slug) = normalize_custom_model_slug(raw_model) {
            let blocked = curation.is_explicitly_disabled(harness, slug)
                || (curation.enforce_allowlist && !curation.is_explicitly_enabled(harness, slug));
            if !blocked {
                return Ok(Some((
                    slug.to_owned(),
                    explicit_effort.unwrap_or(ReasoningEffort::Medium),
                )));
            }
            rejected_by_curation = true;
        }
    }

    if let Some(first) = effective_harness_models.first() {
        return Ok(Some((
            first.id.clone(),
            pick_catalog_effort(first, preferred_effort, explicit_effort),
        )));
    }

    if curation.enforce_allowlist || rejected_by_curation {
        return Err(ApiError::bad_request(
            "model_not_allowed",
            "No enabled models are available for this harness under global model settings.",
        ));
    }

    Ok(None)
}

#[cfg(test)]
fn resolve_import_model_and_effort_from_catalog(
    harness_models: &[CatalogModel],
    discovered_model: Option<&str>,
    discovered_effort: Option<ReasoningEffortLevel>,
) -> Option<(String, ReasoningEffort)> {
    let fallback_harness = harness_models
        .first()
        .map(|model| model.harness.clone())
        .or_else(|| HarnessId::parse("pi").ok())?;
    resolve_import_model_and_effort_with_curation(
        &fallback_harness,
        harness_models,
        harness_models,
        &beamshift_core::model_curation::ModelCurationConfig::default(),
        discovered_model,
        discovered_effort,
    )
    .ok()
    .flatten()
}

fn pair_resolved_tool_blocks(
    import_blocks: &[TerminalSessionImportBlock],
) -> (Vec<bool>, Vec<Option<usize>>) {
    let mut pending_calls: HashMap<&str, VecDeque<usize>> = HashMap::new();
    let mut resolved_calls = vec![false; import_blocks.len()];
    let mut result_to_call = vec![None; import_blocks.len()];

    for (idx, block) in import_blocks.iter().enumerate() {
        match block {
            TerminalSessionImportBlock::ToolCall { call_id, .. } => {
                if !call_id.is_empty() {
                    pending_calls
                        .entry(call_id.as_str())
                        .or_default()
                        .push_back(idx);
                }
            }
            TerminalSessionImportBlock::ToolResult { call_id, .. }
            | TerminalSessionImportBlock::ToolError { call_id, .. } => {
                if let Some(call_idx) = pending_calls
                    .get_mut(call_id.as_str())
                    .and_then(VecDeque::pop_front)
                    && let Some(resolved_slot) = resolved_calls.get_mut(call_idx)
                {
                    *resolved_slot = true;
                    if let Some(result_slot) = result_to_call.get_mut(idx) {
                        *result_slot = Some(call_idx);
                    }
                }
            }
            TerminalSessionImportBlock::UserText { .. }
            | TerminalSessionImportBlock::AssistantText { .. }
            | TerminalSessionImportBlock::Thinking { .. } => {}
        }
    }

    (resolved_calls, result_to_call)
}

fn append_rich_import_blocks(
    blocks: &mut Vec<NewBlock>,
    import_blocks: &[TerminalSessionImportBlock],
) {
    let (resolved_calls, result_to_call) = pair_resolved_tool_blocks(import_blocks);
    let mut emitted_call_batch_index = vec![None; import_blocks.len()];

    for (idx, block) in import_blocks.iter().enumerate() {
        match block {
            TerminalSessionImportBlock::UserText { content } => {
                if !content.is_empty() {
                    blocks.push(NewBlock::visible(BlockPayload::Text {
                        role: Role::User,
                        content: content.clone(),
                        queued_from: None,
                    }));
                }
            }
            TerminalSessionImportBlock::AssistantText { content } => {
                if !content.is_empty() {
                    blocks.push(NewBlock::visible(BlockPayload::Text {
                        role: Role::Assistant,
                        content: content.clone(),
                        queued_from: None,
                    }));
                }
            }
            TerminalSessionImportBlock::Thinking { content } => {
                if !content.is_empty() {
                    blocks.push(NewBlock::visible(BlockPayload::Thinking {
                        content: content.clone(),
                    }));
                }
            }
            TerminalSessionImportBlock::ToolCall {
                call_id,
                name,
                input,
            } => {
                if resolved_calls.get(idx).copied().unwrap_or(false) {
                    let batch_idx = blocks.len();
                    if let Some(slot) = emitted_call_batch_index.get_mut(idx) {
                        *slot = Some(batch_idx);
                    }
                    blocks.push(NewBlock::visible(BlockPayload::ToolCall {
                        call_id: call_id.clone(),
                        name: name.clone(),
                        input: input.clone(),
                        interactive: false,
                    }));
                }
            }
            TerminalSessionImportBlock::ToolResult { call_id, content } => {
                if let Some(call_idx) = result_to_call.get(idx).copied().flatten()
                    && let Some(batch_idx) =
                        emitted_call_batch_index.get(call_idx).copied().flatten()
                {
                    blocks.push(NewBlock::visible(BlockPayload::ToolResult {
                        call_id: call_id.clone(),
                        source_block_id: BlockRef::InBatch(batch_idx),
                        content: content.clone(),
                        render_version: RenderVersion::new(1),
                    }));
                }
            }
            TerminalSessionImportBlock::ToolError { call_id, message } => {
                if let Some(call_idx) = result_to_call.get(idx).copied().flatten()
                    && let Some(batch_idx) =
                        emitted_call_batch_index.get(call_idx).copied().flatten()
                {
                    blocks.push(NewBlock::visible(BlockPayload::ToolError {
                        call_id: call_id.clone(),
                        source_block_id: BlockRef::InBatch(batch_idx),
                        message: message.clone(),
                    }));
                }
            }
        }
    }
}

const fn is_import_block_frontier_transparent(payload: &BlockPayload<BlockRef>) -> bool {
    matches!(
        payload,
        BlockPayload::Text {
            role: Role::System,
            ..
        } | BlockPayload::Attachment {
            role: Role::System,
            ..
        } | BlockPayload::Thinking { .. }
            | BlockPayload::GateResponse { .. }
            | BlockPayload::QueuedUserMessage { .. }
            | BlockPayload::QueuedRemoved { .. }
            | BlockPayload::Status {
                kind: StatusKind::Compacted { .. },
            }
            | BlockPayload::ConversationConfig { .. }
            | BlockPayload::Title { .. }
            | BlockPayload::SystemPrompt { .. }
            | BlockPayload::SkillInjection { .. }
            | BlockPayload::SystemNotice { .. }
    )
}

fn emitted_history_awaits_model(blocks: &[NewBlock]) -> bool {
    let Some(frontier) = blocks
        .iter()
        .rev()
        .find(|block| !is_import_block_frontier_transparent(&block.payload))
    else {
        return false;
    };
    matches!(
        frontier.payload,
        BlockPayload::Text {
            role: Role::User | Role::Tool,
            ..
        } | BlockPayload::Attachment {
            role: Role::User | Role::Tool,
            ..
        } | BlockPayload::ToolResult { .. }
            | BlockPayload::ToolError { .. }
            | BlockPayload::ScheduledWake { .. }
            | BlockPayload::BoardNotification { .. }
            | BlockPayload::SubagentNotification { .. }
            | BlockPayload::TurnRetry { .. }
            | BlockPayload::SlashCommand { .. }
    )
}

fn build_initial_import_blocks(
    kind: ConversationKind,
    harness: &HarnessId,
    model_and_effort: Option<(String, ReasoningEffort)>,
    title: Option<&str>,
    import_blocks: &[TerminalSessionImportBlock],
    turns: &[TerminalSessionPreviewTurn],
) -> Vec<NewBlock> {
    let estimated = if import_blocks.is_empty() {
        turns.len() + 4
    } else {
        import_blocks.len() + 4
    };
    let mut blocks = Vec::with_capacity(estimated);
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
    blocks.push(static_system_prompt_block_for_kind(kind));

    if import_blocks.is_empty() {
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
    } else {
        append_rich_import_blocks(&mut blocks, import_blocks);
    }

    if emitted_history_awaits_model(&blocks) {
        blocks.push(NewBlock::visible(BlockPayload::Status {
            kind: StatusKind::Interrupted { detail: None },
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
        HarnessId, ImportTerminalSessionRequest, ReasoningEffortLevel,
        TerminalSessionImportModeWire,
    };
    use beamshift_core::imported_terminal_session::ImportedTerminalSessionStore;
    use beamshift_core::ledger::{
        Awaiting, BlockPayload, ConversationId, LedgerStore, ReasoningEffort, Role, StatusKind,
    };
    use beamshift_core::manager_catalog::{CatalogModel, CatalogWriteGate, ManagerCatalogStore};
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use beamshift_harness::{
        HarnessManifest, TerminalSessionDiscoveryEnv, agentic_vm_project_state_dir,
    };
    use beamshift_ledger::agency::ratchet::{self, CursorPosition};

    use super::{
        ListTerminalImportsQuery, PreviewTerminalImportQuery, import_terminal_session_with_env,
        list_terminal_imports_with_env, preview_terminal_import_with_env,
        resolve_import_model_and_effort_from_catalog,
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

    fn make_catalog_model(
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
    fn resolves_compound_model_slugs_from_catalog() -> Result<(), ApiTestError> {
        let agy = HarnessId::parse("agy")?;
        let pi = HarnessId::parse("pi")?;
        let agy_models = vec![
            make_catalog_model(
                &agy,
                "gemini-4-neon",
                ReasoningEffort::Medium,
                vec![
                    ReasoningEffort::Low,
                    ReasoningEffort::Medium,
                    ReasoningEffort::High,
                    ReasoningEffort::XHigh,
                ],
            ),
            make_catalog_model(
                &agy,
                "gemini-4-carbon",
                ReasoningEffort::Medium,
                vec![
                    ReasoningEffort::Low,
                    ReasoningEffort::Medium,
                    ReasoningEffort::High,
                ],
            ),
        ];

        for (raw, expected_id, expected_effort) in [
            ("gemini-4-neon-high", "gemini-4-neon", ReasoningEffort::High),
            (
                "gemini-4-neon-xhigh",
                "gemini-4-neon",
                ReasoningEffort::XHigh,
            ),
            (
                "gemini-4-carbon-low",
                "gemini-4-carbon",
                ReasoningEffort::Low,
            ),
            ("GEMINI-4-NEON-HIGH", "gemini-4-neon", ReasoningEffort::High),
            (
                "gemini-4-carbon-xhigh",
                "gemini-4-carbon",
                ReasoningEffort::Medium,
            ),
        ] {
            assert_eq!(
                resolve_import_model_and_effort_from_catalog(&agy_models, Some(raw), None),
                Some((expected_id.to_owned(), expected_effort))
            );
        }

        assert_eq!(
            resolve_import_model_and_effort_from_catalog(
                &agy_models,
                Some("gemini-4-carbon-xhigh"),
                Some(ReasoningEffortLevel::High),
            ),
            Some((String::from("gemini-4-carbon"), ReasoningEffort::High))
        );

        let pi_models = vec![make_catalog_model(
            &pi,
            "google/gemini-4-neon",
            ReasoningEffort::Medium,
            vec![
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
            ],
        )];
        assert_eq!(
            resolve_import_model_and_effort_from_catalog(
                &pi_models,
                Some("google/gemini-4-neon:high"),
                None,
            ),
            Some((String::from("google/gemini-4-neon"), ReasoningEffort::High))
        );
        Ok(())
    }

    #[test]
    fn resolves_explicit_efforts_and_custom_slug_fallbacks() -> Result<(), ApiTestError> {
        let cc = HarnessId::parse("cc")?;
        let cc_models = vec![make_catalog_model(
            &cc,
            "claude-opus-5-5",
            ReasoningEffort::High,
            vec![
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
            ],
        )];
        assert_eq!(
            resolve_import_model_and_effort_from_catalog(&cc_models, Some("claude-opus-5-5"), None),
            Some((String::from("claude-opus-5-5"), ReasoningEffort::High))
        );
        assert_eq!(
            resolve_import_model_and_effort_from_catalog(
                &cc_models,
                Some("claude-opus-5-5"),
                Some(ReasoningEffortLevel::Low),
            ),
            Some((String::from("claude-opus-5-5"), ReasoningEffort::Low))
        );
        assert_eq!(
            resolve_import_model_and_effort_from_catalog(
                &cc_models,
                Some("claude-opus-5-5"),
                Some(ReasoningEffortLevel::XHigh),
            ),
            Some((String::from("claude-opus-5-5"), ReasoningEffort::High))
        );
        assert_eq!(
            resolve_import_model_and_effort_from_catalog(
                &cc_models,
                Some("custom/unlisted-model"),
                None,
            ),
            Some((
                String::from("custom/unlisted-model"),
                ReasoningEffort::Medium
            ))
        );
        assert_eq!(
            resolve_import_model_and_effort_from_catalog(
                &cc_models,
                Some("custom/unlisted-model"),
                Some(ReasoningEffortLevel::High),
            ),
            Some((String::from("custom/unlisted-model"), ReasoningEffort::High))
        );
        Ok(())
    }

    fn seed_agy_rich_transcript(
        fixture: &StopVmRouteFixture,
        agy: &HarnessId,
    ) -> Result<(), ApiTestError> {
        let seeded = fixture.context.store.replace_harness_models_if_allowed(
            agy,
            CatalogWriteGate::Unconditional,
            &[make_catalog_model(
                agy,
                "gemini-4-neon",
                ReasoningEffort::Medium,
                vec![
                    ReasoningEffort::Low,
                    ReasoningEffort::Medium,
                    ReasoningEffort::High,
                    ReasoningEffort::XHigh,
                ],
            )],
        )?;
        assert!(seeded);

        let alpha_dir = fixture.dir.path.join("project-alpha");
        let state_home = fixture.dir.path.join("state");
        let vm_state =
            agentic_vm_project_state_dir(&state_home, "agy", &alpha_dir).ok_or_else(|| {
                ApiTestError::Store(beamshift_store::StoreError::ProjectNotFound {
                    id: String::from("agy-state-dir"),
                })
            })?;
        let tx_dir = vm_state.join("brain/agy-rich-1/.system_generated/logs");
        fs::create_dir_all(&tx_dir)?;
        fs::write(
            tx_dir.join("transcript.jsonl"),
            concat!(
                "{\"step_index\":0,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"content\":\"<USER_REQUEST>\\nCheck server health\\n</USER_REQUEST>\",\"created_at\":\"2026-12-22T09:00:00Z\"}\n",
                "{\"step_index\":1,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"model\":\"gemini-4-neon-high\",\"thinking\":\"Let me inspect Cargo.toml and run a command.\",\"tool_calls\":[{\"name\":\"read_file\",\"args\":{\"Path\":\"\\\"/repo/Cargo.toml\\\"\"}},{\"name\":\"run_command\",\"args\":{\"CommandLine\":\"\\\"cargo check\\\"\"}}],\"created_at\":\"2026-12-22T09:00:05Z\"}\n",
                "{\"step_index\":2,\"source\":\"MODEL\",\"type\":\"GENERIC\",\"status\":\"DONE\",\"content\":\"Created At: 2026-12-22T09:00:05Z\\nCompleted At: 2026-12-22T09:00:06Z\\n[workspace]\",\"created_at\":\"2026-12-22T09:00:06Z\"}\n",
                "{\"step_index\":3,\"source\":\"MODEL\",\"type\":\"GENERIC\",\"status\":\"ERROR\",\"error\":\"missing target\",\"content\":\"Created At: 2026-12-22T09:00:06Z\\nCompleted At: 2026-12-22T09:00:07Z\\nerror\",\"created_at\":\"2026-12-22T09:00:07Z\"}\n",
                "{\"step_index\":4,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"model\":\"gemini-4-neon-high\",\"content\":\"Server workspace checked.\",\"tool_calls\":[{\"name\":\"read_file\",\"args\":{\"Path\":\"\\\"/repo/unclosed.rs\\\"\"}}],\"created_at\":\"2026-12-22T09:00:10Z\"}\n"
            ),
        )?;
        Ok(())
    }

    #[tokio::test]
    async fn imports_agy_compound_model_thinking_and_tools_and_settles_to_awaiting_user()
    -> Result<(), ApiTestError> {
        let (fixture, alpha_id, env) = setup_two_project_import_fixture("bs-ti-agy-rich").await?;
        let agy = HarnessId::parse("agy")?;
        seed_agy_rich_transcript(&fixture, &agy)?;

        let (status, Json(imported)) = import_terminal_session_with_env(
            &fixture.context,
            alpha_id,
            ImportTerminalSessionRequest {
                harness: agy,
                session_id: String::from("agy-rich-1"),
                mode: TerminalSessionImportModeWire::Resume,
                worktree_id: None,
            },
            env,
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED);

        let conv_id = ConversationId::new(imported.conversation_id);
        let conversation = fixture
            .context
            .store
            .get_conversation(conv_id)?
            .ok_or_else(|| {
                ApiTestError::Store(beamshift_store::StoreError::ProjectNotFound {
                    id: String::from("missing-imported-conv"),
                })
            })?;
        let blocks = fixture.context.store.list_blocks(conv_id)?;

        assert!(blocks.iter().any(|block| matches!(
            &block.payload,
            BlockPayload::ConversationConfig {
                harness,
                model,
                reasoning_effort,
            } if harness == "agy"
                && model == "gemini-4-neon"
                && *reasoning_effort == ReasoningEffort::High
        )));
        assert!(blocks.iter().any(|block| matches!(
            &block.payload,
            BlockPayload::Thinking { content } if content == "Let me inspect Cargo.toml and run a command."
        )));

        let tool_call_blocks: Vec<_> = blocks
            .iter()
            .filter(|block| matches!(block.payload, BlockPayload::ToolCall { .. }))
            .collect();
        assert_eq!(tool_call_blocks.len(), 2);
        let first_call_id = tool_call_blocks[0].id;
        let second_call_id = tool_call_blocks[1].id;
        assert!(matches!(
            &tool_call_blocks[0].payload,
            BlockPayload::ToolCall { name, input, .. }
                if name == "read_file" && input == "{\"Path\":\"/repo/Cargo.toml\"}"
        ));
        assert!(blocks.iter().any(|block| matches!(
            &block.payload,
            BlockPayload::ToolResult {
                source_block_id,
                content,
                ..
            } if *source_block_id == first_call_id && content == "[workspace]"
        )));
        assert!(blocks.iter().any(|block| matches!(
            &block.payload,
            BlockPayload::ToolError {
                source_block_id,
                message,
                ..
            } if *source_block_id == second_call_id && message == "missing target"
        )));
        assert!(blocks.iter().any(|block| matches!(
            &block.payload,
            BlockPayload::Text {
                role: Role::Assistant,
                content,
                ..
            } if content == "Server workspace checked."
        )));

        let plan = ratchet::evaluate(&conversation, &blocks);
        assert_eq!(
            plan.position,
            CursorPosition::AtTail {
                frontier: Some(Awaiting::User)
            }
        );
        assert!(!plan.fires_model_turn());
        assert_eq!(plan.redispatch, None);
        assert_eq!(ratchet::is_prefix_settled(&blocks), None);
        assert!(ratchet::send_admissible(&conversation, &blocks));

        fixture.shutdown_context().await;
        Ok(())
    }

    #[tokio::test]
    async fn trailing_user_or_tool_result_import_does_not_fire_model_turn_and_admits_send()
    -> Result<(), ApiTestError> {
        let (fixture, alpha_id, env) = setup_two_project_import_fixture("bs-ti-trailing").await?;
        let agy = HarnessId::parse("agy")?;
        let alpha_dir = fixture.dir.path.join("project-alpha");
        let state_home = fixture.dir.path.join("state");
        let vm_state =
            agentic_vm_project_state_dir(&state_home, "agy", &alpha_dir).ok_or_else(|| {
                ApiTestError::Store(beamshift_store::StoreError::ProjectNotFound {
                    id: String::from("agy-state-dir"),
                })
            })?;

        let user_tail_dir = vm_state.join("brain/agy-user-tail/.system_generated/logs");
        fs::create_dir_all(&user_tail_dir)?;
        fs::write(
            user_tail_dir.join("transcript.jsonl"),
            concat!(
                "{\"step_index\":0,\"source\":\"USER\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"content\":\"<USER_REQUEST>\\nRun tests\\n</USER_REQUEST>\"}\n",
                "{\"step_index\":1,\"source\":\"MODEL\",\"type\":\"THINKING\",\"status\":\"DONE\",\"content\":\"Planning test run\"}\n"
            ),
        )?;

        let tool_tail_dir = vm_state.join("brain/agy-tool-tail/.system_generated/logs");
        fs::create_dir_all(&tool_tail_dir)?;
        fs::write(
            tool_tail_dir.join("transcript.jsonl"),
            concat!(
                "{\"step_index\":0,\"source\":\"USER\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"content\":\"<USER_REQUEST>\\nInspect Cargo.toml\\n</USER_REQUEST>\"}\n",
                "{\"step_index\":1,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"tool_calls\":[{\"name\":\"read_file\",\"args\":{\"Path\":\"\\\"/repo/Cargo.toml\\\"\"}}]}\n",
                "{\"step_index\":2,\"source\":\"MODEL\",\"type\":\"GENERIC\",\"status\":\"DONE\",\"content\":\"[workspace]\"}\n",
                "{\"step_index\":3,\"source\":\"MODEL\",\"type\":\"THINKING\",\"status\":\"DONE\",\"content\":\"Reviewing output\"}\n"
            ),
        )?;

        for session_id in ["agy-user-tail", "agy-tool-tail"] {
            let (status, Json(imported)) = import_terminal_session_with_env(
                &fixture.context,
                alpha_id.clone(),
                ImportTerminalSessionRequest {
                    harness: agy.clone(),
                    session_id: String::from(session_id),
                    mode: TerminalSessionImportModeWire::Resume,
                    worktree_id: None,
                },
                env.clone(),
            )
            .await?;
            assert_eq!(status, StatusCode::CREATED);

            let conv_id = ConversationId::new(imported.conversation_id);
            let conversation = fixture
                .context
                .store
                .get_conversation(conv_id)?
                .ok_or_else(|| {
                    ApiTestError::Store(beamshift_store::StoreError::ProjectNotFound {
                        id: String::from("missing-trailing-conv"),
                    })
                })?;
            let blocks = fixture.context.store.list_blocks(conv_id)?;
            assert!(matches!(
                blocks.last().map(|block| &block.payload),
                Some(BlockPayload::Status {
                    kind: StatusKind::Interrupted { detail: None },
                })
            ));

            let plan = ratchet::evaluate(&conversation, &blocks);
            assert_eq!(
                plan.position,
                CursorPosition::AtTail {
                    frontier: Some(Awaiting::User),
                }
            );
            assert!(!plan.fires_model_turn());
            assert_eq!(plan.redispatch, None);
            assert_eq!(ratchet::is_prefix_settled(&blocks), None);
            assert!(ratchet::send_admissible(&conversation, &blocks));
        }

        fixture.shutdown_context().await;
        Ok(())
    }

    #[test]
    fn resolve_import_model_and_effort_respects_curation_and_allowlist() -> Result<(), ApiTestError>
    {
        use beamshift_core::model_curation::{
            ModelCurationConfig, ModelCurationEntry, ModelCurationSource,
        };

        let agy = HarnessId::parse("agy")?;
        let discovered = vec![
            make_catalog_model(
                &agy,
                "gemini-4-neon",
                ReasoningEffort::Medium,
                vec![
                    ReasoningEffort::Low,
                    ReasoningEffort::Medium,
                    ReasoningEffort::High,
                ],
            ),
            make_catalog_model(
                &agy,
                "gemini-4-carbon",
                ReasoningEffort::Medium,
                vec![ReasoningEffort::Medium, ReasoningEffort::High],
            ),
        ];
        let effective = vec![discovered[1].clone()];
        let disabled_neon = ModelCurationConfig {
            enforce_allowlist: false,
            entries: vec![ModelCurationEntry {
                harness: agy.clone(),
                model_id: String::from("gemini-4-neon"),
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

        let fallback = super::resolve_import_model_and_effort_with_curation(
            &agy,
            &effective,
            &discovered,
            &disabled_neon,
            Some("gemini-4-neon-high"),
            None,
        )?;
        assert_eq!(
            fallback,
            Some((String::from("gemini-4-carbon"), ReasoningEffort::High))
        );

        let empty_allowlist = ModelCurationConfig {
            enforce_allowlist: true,
            entries: Vec::new(),
        };
        let blocked = super::resolve_import_model_and_effort_with_curation(
            &agy,
            &[],
            &discovered,
            &empty_allowlist,
            Some("gemini-4-neon-high"),
            None,
        );
        assert!(matches!(blocked, Err(ref err) if err.error_code() == "model_not_allowed"));
        Ok(())
    }

    #[test]
    fn initial_import_blocks_include_sealed_coding_system_prompt_before_history()
    -> Result<(), ApiTestError> {
        use beamshift_core::ledger::{Block, ConversationKind};
        use beamshift_harness::{TerminalSessionPreviewRole, TerminalSessionPreviewTurn};

        let pi = HarnessId::parse("pi")?;
        let turns = vec![TerminalSessionPreviewTurn {
            role: TerminalSessionPreviewRole::User,
            text: String::from("Continue work"),
            timestamp_ms: None,
        }];
        let new_blocks = super::build_initial_import_blocks(
            ConversationKind::Coding,
            &pi,
            Some((String::from("pi-default"), ReasoningEffort::Medium)),
            Some("Imported chat"),
            &[],
            &turns,
        );
        assert!(matches!(
            new_blocks.first().map(|block| &block.payload),
            Some(BlockPayload::ConversationConfig { .. })
        ));
        assert!(matches!(
            new_blocks.get(1).map(|block| &block.payload),
            Some(BlockPayload::Title { .. })
        ));
        assert!(matches!(
            new_blocks.get(2),
            Some(block)
                if !block.frontend_visible
                    && matches!(
                        &block.payload,
                        BlockPayload::SystemPrompt { content }
                            if content.contains("subagent_spawn")
                    )
        ));
        assert!(matches!(
            new_blocks.get(3).map(|block| &block.payload),
            Some(BlockPayload::Text {
                role: Role::User,
                ..
            })
        ));
        let materialized: Vec<Block> = new_blocks
            .into_iter()
            .enumerate()
            .map(|(idx, block)| {
                let payload = block.payload.try_map_refs(|_| Err(())).ok().unwrap_or(
                    BlockPayload::TurnError {
                        message: String::new(),
                    },
                );
                Block {
                    id: beamshift_core::ledger::BlockId::new(i64::try_from(idx + 1).unwrap_or(1)),
                    created_at: 0,
                    frontend_visible: block.frontend_visible,
                    payload,
                }
            })
            .collect();
        let sealed = crate::ledger_projection::SealedSystemPrefix::from_ledger(&materialized);
        assert!(sealed.is_some_and(|prefix| prefix.as_str().contains("subagent_spawn")));
        Ok(())
    }
}
