// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use beamshift_confined_fs::{paths_equivalent_with_resolved, resolve_existing_path};
use beamshift_contracts::{
    ApiErrorDetails, ApiErrorResponse, CreateDirectoryRequest, CreateDirectoryResponse,
    CreateProjectRequest, FsBrowseResponse, HarnessAuthRequiredDetails, OpenScratchTabRequest,
    OpenTabRequest, OpenTabResponse, PathConflictActionWire, PathConflictDetails,
    PathConflictKindWire, ProjectRecord, ProjectSourceKindWire, ScratchSummary, StopVmResponse,
    TabKindWire, TabOwnerWire, TabStateWire, TabSummary, UpdateProjectRequest, VmCatalogResponse,
};
use beamshift_core::access::Permission;
use beamshift_core::change::{ChangeScope, ChangeSignal, ChangeTopic};
use beamshift_core::ledger::{ConversationId, ConversationKind, LedgerStore};
use beamshift_core::manager_session::{VmId, VmIdError};
use beamshift_core::project::{
    NewProject, Project, ProjectId, ProjectSourceKind, ProjectStore, ProjectUpdate,
};
use beamshift_core::session_mutex::SessionLaunchKind;
use beamshift_core::terminal::{
    LaunchSpec, ScratchSession, TabId, TabKind, TabMeta, TabOwner, TabState, TerminalSize,
};
use beamshift_core::worktree::{NewProjectWorktree, ProjectWorktree, WorktreeId, WorktreeStore};
use beamshift_daemon_protocol::client::{DaemonClient, DaemonClientError};
use beamshift_daemon_protocol::protocol::{DaemonCapability, DaemonErrorWire};
use beamshift_store::{ManagedGitStoreError, StoreError};
use serde::Deserialize;
use tokio::task;
use tracing::{error, warn};
use uuid::Uuid;

use crate::agentd_bridge::AgentdBroker;
use crate::auth::AuthenticatedSession;
use crate::bus::ChangeHub;
use crate::draft_storage;
use crate::fs_browse::{self, FsBrowseError};
use crate::git_prompt::{GitPromptExecContext, GitPromptOperation, GitPromptOwner};
use crate::git_repos;
use crate::harness_consent_api::ensure_entrypoint_allowed_async;
use crate::harness_policy::{HarnessPolicy, InvalidEntrypoint};
use crate::manager_runner::{ManagerRunner, StopOwningVmOutcome};
use crate::manager_vm::{ConversationDirScope, ManagerVmPool};
use crate::mcp_auth::{McpAccessPolicy, McpTokenBroker};
use crate::routes::ServerContext;
use crate::scratch::{self, ProjectRoots, ScratchError};
use crate::scratch_cleanup::load_project_roots;
use crate::session_mutex;
use crate::tab_launch::{
    complete_detached, ensure_entrypoint_authenticated_for_api, launch_scratch_tab,
    open_reserved_project_tab, open_terminal_tab, tab_change_scope,
};
use crate::vms;
use crate::worktrees_api;

// Product decision: keep project display names short enough to fit cleanly in the floating dock.
const MAX_PROJECT_NAME_CHARS: usize = 120;
const DEFAULT_COLS: u16 = 120;
const DEFAULT_ROWS: u16 = 34;

#[derive(Debug, Deserialize)]
pub struct BrowseQuery {
    pub path: Option<String>,
    pub hidden: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct VmCatalogQuery {
    pub project_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct TabsQuery {
    pub project_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct DeleteProjectQuery {
    pub force: Option<u8>,
    pub delete_files: Option<u8>,
}

#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
    details: Option<Box<ApiErrorDetails>>,
}

impl ApiError {
    pub(crate) fn bad_request(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code,
            message: message.into(),
            details: None,
        }
    }

    pub(crate) fn not_found(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            code,
            message: message.into(),
            details: None,
        }
    }

    pub(crate) fn forbidden(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            code,
            message: message.into(),
            details: None,
        }
    }

    pub(crate) fn conflict(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            code,
            message: message.into(),
            details: None,
        }
    }

    pub(crate) fn harness_auth_required(
        message: impl Into<String>,
        details: HarnessAuthRequiredDetails,
    ) -> Self {
        Self {
            status: StatusCode::PRECONDITION_REQUIRED,
            code: "harness_auth_required",
            message: message.into(),
            details: Some(Box::new(ApiErrorDetails::HarnessAuthRequired(details))),
        }
    }

    pub(crate) fn path_already_exists(
        message: impl Into<String>,
        details: PathConflictDetails,
    ) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            code: "path_already_exists",
            message: message.into(),
            details: Some(Box::new(ApiErrorDetails::PathConflict(details))),
        }
    }

    pub(crate) fn path_conflict_action_not_allowed(
        message: impl Into<String>,
        details: PathConflictDetails,
    ) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            code: "conflict_action_not_allowed",
            message: message.into(),
            details: Some(Box::new(ApiErrorDetails::PathConflict(details))),
        }
    }

    pub(crate) fn unavailable(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            code,
            message: message.into(),
            details: None,
        }
    }

    pub(crate) fn bad_gateway(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_GATEWAY,
            code,
            message: message.into(),
            details: None,
        }
    }

    pub(crate) fn gateway_timeout(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::GATEWAY_TIMEOUT,
            code,
            message: message.into(),
            details: None,
        }
    }

    pub(crate) fn internal(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            code: "internal_error",
            message: message.into(),
            details: None,
        }
    }

    #[must_use]
    pub(crate) const fn status_code(&self) -> StatusCode {
        self.status
    }

    #[must_use]
    pub(crate) const fn error_code(&self) -> &'static str {
        self.code
    }

    #[must_use]
    pub(crate) fn message(&self) -> &str {
        &self.message
    }

    #[must_use]
    pub(crate) fn into_error_response(self) -> (StatusCode, ApiErrorResponse) {
        let status = self.status_code();
        let code = self.error_code().to_owned();
        (
            status,
            ApiErrorResponse {
                code,
                message: self.message,
                details: self.details.map(|boxed| *boxed),
            },
        )
    }

    fn from_fs(err: &FsBrowseError) -> Self {
        match err {
            FsBrowseError::EmptyPath => Self::bad_request("empty_path", err.to_string()),
            FsBrowseError::NotAbsolute { .. } => {
                Self::bad_request("relative_path", err.to_string())
            }
            FsBrowseError::NotFound { .. } => Self::not_found("path_not_found", err.to_string()),
            FsBrowseError::NotDirectory { .. } => {
                Self::bad_request("not_directory", err.to_string())
            }
            FsBrowseError::ManagedStorageOverlap => {
                Self::bad_request("managed_storage_overlap", err.to_string())
            }
            FsBrowseError::PermissionDenied { .. } => {
                Self::forbidden("permission_denied", err.to_string())
            }
            FsBrowseError::InvalidPath => Self::bad_request("invalid_path", err.to_string()),
            FsBrowseError::InvalidName => Self::bad_request("invalid_name", err.to_string()),
            FsBrowseError::AlreadyExists => Self::conflict("already_exists", err.to_string()),
            FsBrowseError::Io { .. } => {
                error!(%err, "filesystem browse failed");
                Self::internal("failed to read server directory")
            }
            FsBrowseError::CreateFailed { .. } => {
                error!(%err, "filesystem directory creation failed");
                Self::internal("failed to create server directory")
            }
        }
    }

    pub(crate) fn from_store(err: StoreError) -> Self {
        match err {
            StoreError::DuplicateRootPath { .. } => {
                Self::conflict("duplicate_root_path", "A project already uses this folder.")
            }
            StoreError::ManagedGit(ManagedGitStoreError::RootPathImmutable { .. }) => {
                Self::bad_request(
                    "managed_project_root_immutable",
                    "Cannot change the storage path of a managed Git project.",
                )
            }
            StoreError::ManagedGit(ManagedGitStoreError::DuplicateWorktreePath { .. }) => {
                Self::conflict(
                    "duplicate_worktree_path",
                    "A worktree already uses this path.",
                )
            }
            StoreError::ManagedGit(ManagedGitStoreError::PrimaryWorktreeAlreadyExists {
                ..
            }) => Self::conflict(
                "primary_worktree_already_exists",
                "This project already has a primary worktree.",
            ),
            StoreError::ProjectNotFound { .. } => {
                Self::not_found("project_not_found", "Project not found.")
            }
            other => {
                error!(%other, "database operation failed");
                Self::internal("failed to persist change")
            }
        }
    }

    pub(crate) fn from_daemon(err: &DaemonClientError) -> Self {
        match err {
            DaemonClientError::Daemon(refusal @ DaemonErrorWire::ToolchainNotConfigured { .. }) => {
                Self::unavailable("vm_toolchain_unconfigured", refusal.to_string())
            }
            DaemonClientError::Daemon(DaemonErrorWire::ShuttingDown) => Self::unavailable(
                "terminal_daemon_shutting_down",
                "The terminal daemon is shutting down. Open the terminal again once it has restarted.",
            ),
            DaemonClientError::Daemon(refusal @ DaemonErrorWire::TabNotFound { .. }) => {
                Self::not_found("tab_not_found", refusal.to_string())
            }
            DaemonClientError::Daemon(refusal @ DaemonErrorWire::OpenCancelled { .. }) => {
                Self::conflict("tab_open_cancelled", refusal.to_string())
            }
            DaemonClientError::Daemon(refusal @ DaemonErrorWire::CommandFailed { .. }) => {
                Self::internal(refusal.to_string())
            }
            DaemonClientError::UnsupportedCapability(DaemonCapability::VmToolchain) => {
                Self::unavailable(
                    "daemon_outdated",
                    "The running terminal daemon does not support the current VM toolchain. Close active terminal tabs or VMs so the daemon can restart before launching a new VM.",
                )
            }
            DaemonClientError::UnsupportedCapability(capability) => Self::unavailable(
                "daemon_capability_unsupported",
                format!("The running terminal daemon does not support {capability}."),
            ),
            DaemonClientError::Daemon(refusal @ DaemonErrorWire::Unsupported { .. }) => {
                Self::unavailable("daemon_operation_unsupported", refusal.to_string())
            }
            other => {
                error!(error = other as &dyn Error, "terminal operation failed");
                Self::internal("terminal operation failed")
            }
        }
    }

    pub(crate) fn from_scratch(err: &ScratchError) -> Self {
        error!(%err, "scratch session creation failed");
        Self::internal("failed to create scratch session")
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, body) = self.into_error_response();
        (status, Json(body)).into_response()
    }
}

pub async fn list_projects(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
) -> Result<Json<Vec<ProjectRecord>>, ApiError> {
    let store = Arc::clone(&context.store);
    let data_dir = context.data_dir.clone();
    let permissions = Arc::clone(&session.permissions);
    let can_list_all = permissions.allows_untargeted(Permission::ProjectsRead);
    let records = task::spawn_blocking(move || -> Result<Vec<ProjectRecord>, ApiError> {
        let projects = store.list_projects().map_err(ApiError::from_store)?;
        Ok(projects
            .into_iter()
            .filter(|project| {
                can_list_all || permissions.allows_project(Permission::ProjectRead, &project.id)
            })
            .map(|project| {
                let has_managed = project_has_managed_files(&data_dir, store.as_ref(), &project);
                project_to_record(project, has_managed)
            })
            .collect())
    })
    .await
    .map_err(|_| ApiError::internal("storage task failed"))??;

    Ok(Json(records))
}

pub async fn create_project(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Json(payload): Json<CreateProjectRequest>,
) -> Result<(StatusCode, Json<ProjectRecord>), ApiError> {
    session.require_untargeted(Permission::ProjectsCreate)?;
    let scratch_cleanup = Arc::clone(&context.scratch_cleanup);
    let data_dir = context.data_dir.clone();

    let created = match payload {
        CreateProjectRequest::Local {
            name,
            root_path,
            on_conflict,
        } => {
            let valid_name = validate_project_name(&name)?;
            task::spawn_blocking(move || -> Result<ProjectRecord, ApiError> {
                create_local_project_blocking(
                    &scratch_cleanup,
                    &data_dir,
                    valid_name,
                    &root_path,
                    on_conflict,
                )
            })
            .await
            .map_err(|_| ApiError::internal("storage task failed"))??
        }
        CreateProjectRequest::InitGit {
            name,
            default_branch,
            on_conflict,
        } => {
            let valid_name = validate_project_name(&name)?;
            task::spawn_blocking(move || -> Result<ProjectRecord, ApiError> {
                let project = create_init_git_project_with_id_blocking(
                    &scratch_cleanup,
                    &data_dir,
                    ProjectId::new(Uuid::new_v4().to_string()),
                    valid_name,
                    default_branch.as_deref(),
                    on_conflict,
                )?;
                Ok(project_to_record(project, true))
            })
            .await
            .map_err(|_| ApiError::internal("git project initialization task failed"))??
        }
        CreateProjectRequest::CloneGit {
            name,
            remote_url,
            on_conflict,
        } => {
            create_clone_git_project_async(&session, &context, name, remote_url, on_conflict)
                .await?
        }
    };

    let created_pid = ProjectId::new(created.id.clone());
    context.bus.push(ChangeSignal::for_project(
        ChangeTopic::Projects,
        created_pid.clone(),
    ));
    context
        .bus
        .push(ChangeSignal::for_project(ChangeTopic::Board, created_pid));

    Ok((StatusCode::CREATED, Json(created)))
}

async fn create_clone_git_project_async(
    session: &AuthenticatedSession,
    context: &Arc<ServerContext>,
    name: String,
    remote_url: String,
    on_conflict: Option<PathConflictActionWire>,
) -> Result<ProjectRecord, ApiError> {
    let valid_name = validate_project_name(&name)?;
    let valid_remote = git_repos::validate_remote_url(&remote_url)
        .map_err(|err| worktrees_api::map_git_repo_error(&err))?;
    let owner = GitPromptOwner {
        session_id: session.session.session_id,
        role_id: session.session.role_id,
        operation: GitPromptOperation::Clone,
        project_id: None,
        target: Some(crate::session_git::redact_url_credentials(&valid_remote)),
    };
    let prompt_guard = context
        .git_prompts
        .begin_operation(owner, &context.shutdown)
        .map_err(|err| {
            error!(%err, "failed to prepare interactive git askpass session for clone");
            ApiError::internal("Failed to initialize interactive Git prompt session.")
        })?;
    let prompt_ctx = prompt_guard.exec_context();
    let scratch_cleanup = Arc::clone(&context.scratch_cleanup);
    let data_dir = context.data_dir.clone();
    let outcome = task::spawn_blocking(move || -> Result<ProjectRecord, ApiError> {
        let project = create_clone_git_project_with_id_blocking(
            &scratch_cleanup,
            &data_dir,
            ProjectId::new(Uuid::new_v4().to_string()),
            valid_name,
            valid_remote,
            on_conflict,
            Some(&prompt_ctx),
        )?;
        Ok(project_to_record(project, true))
    })
    .await
    .map_err(|_| ApiError::internal("git project clone task failed"))?;
    let cancelled = prompt_guard.was_cancelled_by_user();
    drop(prompt_guard);
    match outcome {
        Ok(record) => Ok(record),
        Err(_) if cancelled => Err(ApiError::conflict(
            "git_operation_cancelled",
            "Git clone was cancelled.",
        )),
        Err(err) => Err(err),
    }
}

fn collect_active_managed_paths(
    store: &beamshift_store::SqliteStore,
    exclude_project_id: Option<&ProjectId>,
) -> Result<Vec<PathBuf>, ApiError> {
    let projects = store.list_projects().map_err(ApiError::from_store)?;
    let worktrees = store.list_all_worktrees().map_err(ApiError::from_store)?;
    let mut paths = Vec::new();
    for project in projects {
        if exclude_project_id == Some(&project.id) {
            continue;
        }
        if project.source_kind == ProjectSourceKind::ManagedGit {
            paths.push(PathBuf::from(project.root_path));
        }
    }
    for wt in worktrees {
        if exclude_project_id == Some(&wt.project_id) {
            continue;
        }
        paths.push(PathBuf::from(wt.path));
    }
    Ok(paths)
}

fn create_local_project_blocking(
    scratch_cleanup: &crate::scratch_cleanup::ScratchCleanup,
    data_dir: &FsPath,
    valid_name: String,
    root_path: &str,
    on_conflict: Option<PathConflictActionWire>,
) -> Result<ProjectRecord, ApiError> {
    let (canonical, adoptable_bare_seg) = scratch_cleanup.update_project_roots(|store| {
        let active_managed = collect_active_managed_paths(store, None)?;
        let canonical = fs_browse::validate_project_directory(root_path, data_dir, &active_managed)
            .map_err(|err| ApiError::from_fs(&err))?;
        let bare_seg =
            fs_browse::is_adoptable_kept_bare_repo_dir(FsPath::new(&canonical), data_dir);
        Ok::<(String, Option<String>), ApiError>((canonical, bare_seg))
    })?;

    if let Some(bare_seg) = adoptable_bare_seg {
        let bare_path = FsPath::new(&canonical);
        let branch = git_repos::read_default_branch(bare_path)
            .map_err(|err| worktrees_api::map_git_repo_error(&err))?;
        let project_id = scratch_cleanup.update_project_roots(|store| {
            let candidate = ProjectId::new(bare_seg);
            let exists = store
                .get_explicit_project(&candidate)
                .map_err(ApiError::from_store)?
                .is_some();
            Ok::<ProjectId, ApiError>(if exists {
                ProjectId::new(Uuid::new_v4().to_string())
            } else {
                candidate
            })
        })?;
        let input = NewProject {
            id: project_id,
            name: valid_name,
            root_path: canonical,
            source_kind: ProjectSourceKind::ManagedGit,
            remote_url: None,
        };
        let project = adopt_kept_managed_project(scratch_cleanup, data_dir, &input, &branch)?;
        return Ok(project_to_record(project, true));
    }

    if on_conflict == Some(PathConflictActionWire::Convert)
        && !FsPath::new(&canonical).join(".git").exists()
    {
        git_repos::init_git_repo_in_place(FsPath::new(&canonical))
            .map_err(|err| worktrees_api::map_git_repo_error(&err))?;
    }

    let project = scratch_cleanup.update_project_roots(|store| {
        let input = NewProject {
            id: ProjectId::new(Uuid::new_v4().to_string()),
            name: valid_name,
            root_path: canonical,
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        };
        store.create_project(&input).map_err(ApiError::from_store)
    })?;
    Ok(project_to_record(project, false))
}

fn adopt_kept_managed_project(
    scratch_cleanup: &crate::scratch_cleanup::ScratchCleanup,
    data_dir: &FsPath,
    input: &NewProject,
    default_branch: &str,
) -> Result<Project, ApiError> {
    let bare_path = FsPath::new(&input.root_path);
    let existing_wt = git_repos::find_checked_out_worktree_in_project_dir(
        data_dir,
        bare_path,
        &input.id,
        default_branch,
    )
    .map_err(|err| worktrees_api::map_git_repo_error(&err))?;
    let (worktree_id, wt_path) = if let Some((existing_id, existing_path)) = existing_wt {
        let path_str = git_repos::path_to_utf8(&existing_path)
            .map_err(|err| worktrees_api::map_git_repo_error(&err))?;
        (existing_id, path_str)
    } else {
        let worktree_id = WorktreeId::new(Uuid::new_v4().to_string());
        let created = git_repos::create_worktree(
            data_dir,
            bare_path,
            &input.id,
            &worktree_id,
            default_branch,
        )
        .map_err(|err| worktrees_api::map_git_repo_error(&err))?;
        let path_str = git_repos::path_to_utf8(&created.path)
            .map_err(|err| worktrees_api::map_git_repo_error(&err))?;
        (worktree_id, path_str)
    };
    let primary_wt = NewProjectWorktree {
        id: worktree_id,
        project_id: input.id.clone(),
        name: default_branch.to_owned(),
        branch: Some(default_branch.to_owned()),
        path: wt_path,
        is_primary: true,
    };
    scratch_cleanup.update_project_roots(|store| {
        let (project, _) = store
            .create_project_with_primary_worktree(input, &primary_wt)
            .map_err(ApiError::from_store)?;
        Ok(project)
    })
}

enum ManagedRepoPrep {
    CreateFresh,
    Reused(PathBuf),
}

fn prepare_managed_repo_target(
    data_dir: &FsPath,
    project_id: &ProjectId,
    on_conflict: Option<PathConflictActionWire>,
) -> Result<ManagedRepoPrep, ApiError> {
    let repos_dir = git_repos::prepare_managed_repos_dir(data_dir)
        .map_err(|err| worktrees_api::map_git_repo_error(&err))?;
    let repo_name = format!("{}.git", project_id.as_str());
    let bare_path = repos_dir.join(&repo_name);
    match std::fs::symlink_metadata(&bare_path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ManagedRepoPrep::CreateFresh);
        }
        Err(source) => {
            return Err(worktrees_api::map_git_repo_error(
                &git_repos::GitRepoError::PrepareDirectory {
                    path: bare_path,
                    source,
                },
            ));
        }
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Err(worktrees_api::map_git_repo_error(
                &git_repos::GitRepoError::UntrustedWorktreePath { path: bare_path },
            ));
        }
        Ok(_) => {}
    }

    let is_bare = git_repos::is_bare_git_repo(&bare_path);
    let existing_path = git_repos::path_to_utf8(&bare_path)
        .map_err(|err| worktrees_api::map_git_repo_error(&err))?;
    let allowed_actions = if is_bare {
        vec![
            PathConflictActionWire::Reuse,
            PathConflictActionWire::MoveAside,
            PathConflictActionWire::Delete,
        ]
    } else {
        vec![
            PathConflictActionWire::MoveAside,
            PathConflictActionWire::Delete,
        ]
    };
    let details = PathConflictDetails {
        existing_path,
        kind: if is_bare {
            PathConflictKindWire::ManagedRepo
        } else {
            PathConflictKindWire::NonEmptyDirectory
        },
        allowed_actions: allowed_actions.clone(),
        hint: Some(String::from(
            "A managed repository directory already exists on disk.",
        )),
    };

    let Some(action) = on_conflict else {
        return Err(ApiError::path_already_exists(
            "A managed repository directory already exists on disk.",
            details,
        ));
    };
    if !allowed_actions.contains(&action) {
        return Err(ApiError::path_conflict_action_not_allowed(
            "The requested conflict action is not valid for this managed repository path.",
            details,
        ));
    }

    match action {
        PathConflictActionWire::Reuse => Ok(ManagedRepoPrep::Reused(bare_path)),
        PathConflictActionWire::MoveAside => {
            let moved = git_repos::move_aside_confined_dir(&repos_dir, &repo_name)
                .map_err(|err| worktrees_api::map_git_repo_error(&err))?;
            drop(moved);
            Ok(ManagedRepoPrep::CreateFresh)
        }
        PathConflictActionWire::Delete => {
            git_repos::remove_managed_project_dirs(data_dir, project_id, &bare_path);
            Ok(ManagedRepoPrep::CreateFresh)
        }
        PathConflictActionWire::Convert | PathConflictActionWire::Unknown => {
            Err(ApiError::path_conflict_action_not_allowed(
                "The requested conflict action is not valid for this managed repository path.",
                details,
            ))
        }
    }
}

fn create_init_git_project_with_id_blocking(
    scratch_cleanup: &crate::scratch_cleanup::ScratchCleanup,
    data_dir: &FsPath,
    project_id: ProjectId,
    valid_name: String,
    default_branch: Option<&str>,
    on_conflict: Option<PathConflictActionWire>,
) -> Result<Project, ApiError> {
    let prep = prepare_managed_repo_target(data_dir, &project_id, on_conflict)?;
    if let ManagedRepoPrep::Reused(bare_path) = prep {
        let branch = git_repos::read_default_branch(&bare_path)
            .map_err(|err| worktrees_api::map_git_repo_error(&err))?;
        let root_path = git_repos::path_to_utf8(&bare_path)
            .map_err(|err| worktrees_api::map_git_repo_error(&err))?;
        let input = NewProject {
            id: project_id,
            name: valid_name,
            root_path,
            source_kind: ProjectSourceKind::ManagedGit,
            remote_url: None,
        };
        return adopt_kept_managed_project(scratch_cleanup, data_dir, &input, &branch);
    }

    let branch = git_repos::resolve_initial_branch(default_branch)
        .map_err(|err| worktrees_api::map_git_repo_error(&err))?;
    let bare_path = git_repos::init_bare_repo(data_dir, &project_id, &branch)
        .map_err(|err| worktrees_api::map_git_repo_error(&err))?;
    let root_path = match git_repos::path_to_utf8(&bare_path) {
        Ok(path) => path,
        Err(err) => {
            git_repos::remove_managed_project_dirs(data_dir, &project_id, &bare_path);
            return Err(worktrees_api::map_git_repo_error(&err));
        }
    };
    let input = NewProject {
        id: project_id,
        name: valid_name,
        root_path,
        source_kind: ProjectSourceKind::ManagedGit,
        remote_url: None,
    };
    persist_managed_project(scratch_cleanup, data_dir, &input, &branch)
}

fn create_clone_git_project_with_id_blocking(
    scratch_cleanup: &crate::scratch_cleanup::ScratchCleanup,
    data_dir: &FsPath,
    project_id: ProjectId,
    valid_name: String,
    valid_remote: String,
    on_conflict: Option<PathConflictActionWire>,
    prompt_ctx: Option<&GitPromptExecContext>,
) -> Result<Project, ApiError> {
    let prep = prepare_managed_repo_target(data_dir, &project_id, on_conflict)?;
    if let ManagedRepoPrep::Reused(bare_path) = prep {
        let branch = git_repos::read_default_branch(&bare_path)
            .map_err(|err| worktrees_api::map_git_repo_error(&err))?;
        let root_path = git_repos::path_to_utf8(&bare_path)
            .map_err(|err| worktrees_api::map_git_repo_error(&err))?;
        let input = NewProject {
            id: project_id,
            name: valid_name,
            root_path,
            source_kind: ProjectSourceKind::ManagedGit,
            remote_url: Some(valid_remote),
        };
        return adopt_kept_managed_project(scratch_cleanup, data_dir, &input, &branch);
    }

    let bare_path = git_repos::clone_bare_repo(data_dir, &project_id, &valid_remote, prompt_ctx)
        .map_err(|err| worktrees_api::map_git_repo_error(&err))?;
    let branch = match git_repos::read_default_branch(&bare_path) {
        Ok(branch) => branch,
        Err(err) => {
            git_repos::remove_managed_project_dirs(data_dir, &project_id, &bare_path);
            return Err(worktrees_api::map_git_repo_error(&err));
        }
    };
    let root_path = match git_repos::path_to_utf8(&bare_path) {
        Ok(path) => path,
        Err(err) => {
            git_repos::remove_managed_project_dirs(data_dir, &project_id, &bare_path);
            return Err(worktrees_api::map_git_repo_error(&err));
        }
    };
    let input = NewProject {
        id: project_id,
        name: valid_name,
        root_path,
        source_kind: ProjectSourceKind::ManagedGit,
        remote_url: Some(valid_remote),
    };
    persist_managed_project(scratch_cleanup, data_dir, &input, &branch)
}

fn persist_managed_project(
    scratch_cleanup: &crate::scratch_cleanup::ScratchCleanup,
    data_dir: &FsPath,
    input: &NewProject,
    default_branch: &str,
) -> Result<Project, ApiError> {
    let worktree_id = WorktreeId::new(Uuid::new_v4().to_string());
    persist_managed_project_with_worktree_id(
        scratch_cleanup,
        data_dir,
        input,
        worktree_id,
        default_branch,
    )
}

fn persist_managed_project_with_worktree_id(
    scratch_cleanup: &crate::scratch_cleanup::ScratchCleanup,
    data_dir: &FsPath,
    input: &NewProject,
    worktree_id: WorktreeId,
    default_branch: &str,
) -> Result<Project, ApiError> {
    let bare_path = FsPath::new(&input.root_path);
    let created_wt = match git_repos::create_worktree(
        data_dir,
        bare_path,
        &input.id,
        &worktree_id,
        default_branch,
    ) {
        Ok(created) => created,
        Err(err) => {
            git_repos::remove_managed_project_dirs(data_dir, &input.id, bare_path);
            return Err(worktrees_api::map_git_repo_error(&err));
        }
    };
    let wt_path = match git_repos::path_to_utf8(&created_wt.path) {
        Ok(path) => path,
        Err(err) => {
            git_repos::remove_managed_project_dirs(data_dir, &input.id, bare_path);
            return Err(worktrees_api::map_git_repo_error(&err));
        }
    };
    let primary_wt = NewProjectWorktree {
        id: worktree_id,
        project_id: input.id.clone(),
        name: default_branch.to_owned(),
        branch: Some(default_branch.to_owned()),
        path: wt_path,
        is_primary: true,
    };
    let outcome = scratch_cleanup.update_project_roots(|store| {
        let (project, _) = store
            .create_project_with_primary_worktree(input, &primary_wt)
            .map_err(ApiError::from_store)?;
        Ok(project)
    });
    if outcome.is_err() {
        git_repos::remove_managed_project_dirs(data_dir, &input.id, bare_path);
    }
    outcome
}

pub async fn update_project(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<String>,
    Json(payload): Json<UpdateProjectRequest>,
) -> Result<StatusCode, ApiError> {
    let project_id = ProjectId::new(id);
    session.require_project(Permission::ProjectUpdate, &project_id)?;
    let name = validate_project_name(&payload.name)?;
    let raw_path = payload.root_path;
    let scratch_cleanup = Arc::clone(&context.scratch_cleanup);
    let data_dir = context.data_dir.clone();

    let updated = task::spawn_blocking(move || -> Result<Option<Project>, ApiError> {
        scratch_cleanup.update_project_roots(|store| {
            let Some(existing) = store
                .get_explicit_project(&project_id)
                .map_err(ApiError::from_store)?
            else {
                return Ok(None);
            };
            let next_root_path = match (existing.source_kind, raw_path) {
                (ProjectSourceKind::Local, Some(path)) => {
                    let active_managed = collect_active_managed_paths(store, Some(&project_id))?;
                    let canonical =
                        fs_browse::validate_project_directory(&path, &data_dir, &active_managed)
                            .map_err(|err| ApiError::from_fs(&err))?;
                    Some(canonical)
                }
                (ProjectSourceKind::ManagedGit, Some(path)) => {
                    let trimmed = path.trim();
                    (!trimmed.is_empty()).then(|| trimmed.to_owned())
                }
                (ProjectSourceKind::Local | ProjectSourceKind::ManagedGit, None) => None,
            };
            let input = ProjectUpdate {
                id: project_id,
                name,
                root_path: next_root_path,
            };
            store.update_project(&input).map_err(ApiError::from_store)
        })
    })
    .await
    .map_err(|_| ApiError::internal("storage task failed"))??;

    if updated.is_none() {
        return Err(ApiError::not_found(
            "project_not_found",
            "Project not found.",
        ));
    }

    Ok(StatusCode::NO_CONTENT)
}

pub async fn delete_project(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<String>,
    Query(query): Query<DeleteProjectQuery>,
) -> Result<StatusCode, ApiError> {
    let force = query.force.unwrap_or(0) != 0;
    let delete_files = query.delete_files.unwrap_or(0) != 0;
    let project_id = ProjectId::new(id);
    session.require_project(Permission::ProjectDelete, &project_id)?;
    let lifecycle_guard = context.project_lifecycle_lock.lock().await;
    let project = load_project(&context, &project_id).await?;

    let has_worktrees = project_has_worktrees(&context, &project).await?;
    let live_tabs = if has_worktrees {
        context
            .daemon
            .list_tabs(Some(&project_id))
            .await
            .map_err(|err| ApiError::from_daemon(&err))?
    } else {
        Vec::new()
    };

    let store = Arc::clone(&context.store);
    let project_for_check = project.clone();
    let conversation_ids = task::spawn_blocking(move || {
        verify_project_deletable_and_list_conversations(
            store.as_ref(),
            &project_for_check,
            &live_tabs,
            delete_files,
            force,
        )
    })
    .await
    .map_err(|_| ApiError::internal("storage task failed"))??;

    let manager_vms = Arc::clone(&context.manager_vms);
    let runner_for_cleanup = Arc::clone(&context.manager_runner);
    let store = Arc::clone(&context.store);
    let conv_ids_to_evict = conversation_ids.clone();
    let removed = context
        .manager_runner
        .stop_conversations_and_commit(&conversation_ids, || async move {
            for &conv_id in &conv_ids_to_evict {
                if !manager_vms.evict_conversation(conv_id).await {
                    return Err(ApiError::internal(format!(
                        "Failed to stop the running VM for conversation {}.",
                        conv_id.as_i64()
                    )));
                }
            }
            let deleted = task::spawn_blocking(move || {
                store
                    .delete_project(&project_id)
                    .map_err(ApiError::from_store)
            })
            .await
            .map_err(|_| ApiError::internal("storage task failed"))??;
            if deleted {
                for conv_id in conv_ids_to_evict {
                    runner_for_cleanup.forget_conversation(conv_id);
                    manager_vms.clear_conversation_access_binding(conv_id).await;
                    if let Err(err) = manager_vms
                        .remove_conversation_dirs(conv_id, ConversationDirScope::All)
                        .await
                    {
                        warn!(
                            conversation_id = conv_id.as_i64(),
                            %err,
                            "failed to remove manager conversation directories on project deletion"
                        );
                    }
                }
            }
            Ok(deleted)
        })
        .await?;

    if removed {
        let deleted_project_id = project.id.clone();
        context
            .manager_attachments
            .delete_project(&project.id)
            .await;
        context.board_attachments.delete_project(&project.id).await;
        remove_deleted_project_dirs(context.data_dir.clone(), project, delete_files).await;
        context.schedule_notify.notify_one();
        context.bus.push(ChangeSignal::for_project(
            ChangeTopic::Projects,
            deleted_project_id,
        ));
    }
    drop(lifecycle_guard);

    if !removed {
        return Err(ApiError::not_found(
            "project_not_found",
            "Project not found.",
        ));
    }

    Ok(StatusCode::NO_CONTENT)
}

async fn project_has_worktrees(
    context: &ServerContext,
    project: &Project,
) -> Result<bool, ApiError> {
    if project.source_kind == ProjectSourceKind::ManagedGit {
        return Ok(true);
    }
    let store = Arc::clone(&context.store);
    let project_id = project.id.clone();
    Ok(
        task::spawn_blocking(move || store.list_worktrees(&project_id))
            .await
            .map_err(|_| ApiError::internal("storage task failed"))?
            .map_err(ApiError::from_store)?
            .into_iter()
            .next()
            .is_some(),
    )
}

fn verify_project_deletable_and_list_conversations(
    store: &beamshift_store::SqliteStore,
    project: &Project,
    live_tabs: &[beamshift_core::terminal::TabMeta],
    delete_files: bool,
    force: bool,
) -> Result<Vec<ConversationId>, ApiError> {
    let worktrees = store
        .list_worktrees(&project.id)
        .map_err(ApiError::from_store)?;
    if project.source_kind == ProjectSourceKind::ManagedGit || !worktrees.is_empty() {
        if worktrees_api::project_has_active_sessions(store, &worktrees, live_tabs)? {
            return Err(ApiError::conflict(
                "project_has_active_sessions",
                "Stop running VMs and close active terminals in this project before deleting it.",
            ));
        }
        if delete_files && !force && !worktrees.is_empty() {
            let Some(backend) = git_repos::resolve_project_worktree_backend(project) else {
                return Err(ApiError::conflict(
                    "project_has_dirty_worktrees",
                    "Cannot verify whether project worktrees have uncommitted changes because the repository backend is unavailable. Force-delete to remove the project anyway.",
                ));
            };
            if worktrees.iter().any(|worktree| {
                git_repos::inspect_backend_worktree(
                    &backend,
                    &worktree.id,
                    FsPath::new(&worktree.path),
                )
                .dirty
            }) {
                return Err(ApiError::conflict(
                    "project_has_dirty_worktrees",
                    "One or more worktrees have uncommitted changes or could not be verified. Force-delete to remove the project anyway.",
                ));
            }
        }
    }
    let mut conversation_ids: Vec<ConversationId> = store
        .list_conversations_by_kind(&project.id, ConversationKind::Manager)
        .map_err(ApiError::from_store)?
        .into_iter()
        .map(|conv| conv.id)
        .collect();
    conversation_ids.extend(
        store
            .list_conversations_by_kind(&project.id, ConversationKind::Coding)
            .map_err(ApiError::from_store)?
            .into_iter()
            .map(|conv| conv.id),
    );
    Ok(conversation_ids)
}

async fn remove_deleted_project_dirs(data_dir: PathBuf, project: Project, delete_files: bool) {
    if let Err(err) = task::spawn_blocking(move || {
        draft_storage::remove_project_drafts_dir(&data_dir, &project.id);
        if !delete_files {
            return;
        }
        match project.source_kind {
            ProjectSourceKind::ManagedGit => {
                git_repos::remove_managed_project_dirs(
                    &data_dir,
                    &project.id,
                    FsPath::new(&project.root_path),
                );
            }
            ProjectSourceKind::Local => match git_repos::resolve_project_worktree_backend(&project)
            {
                Some(git_repos::ProjectWorktreeBackend::RepoManifest(repo_root)) => {
                    crate::workspace_vcs::repo_worktrees::remove_local_repo_project_worktrees(
                        &data_dir,
                        &project.id,
                        &repo_root,
                    );
                }
                Some(git_repos::ProjectWorktreeBackend::SingleGit(git_repo)) => {
                    git_repos::remove_local_project_worktrees(
                        &data_dir,
                        &project.id,
                        Some(&git_repo),
                    );
                }
                None => {
                    git_repos::remove_local_project_worktrees(&data_dir, &project.id, None);
                }
            },
        }
    })
    .await
    {
        warn!(%err, "project directory cleanup task ended abnormally");
    }
}

pub async fn browse_fs(
    session: AuthenticatedSession,
    Query(query): Query<BrowseQuery>,
) -> Result<Json<FsBrowseResponse>, ApiError> {
    session.require_untargeted(Permission::HostFsBrowse)?;
    let requested = query.path;
    let show_hidden = query.hidden.unwrap_or(false);

    let listing =
        task::spawn_blocking(move || fs_browse::browse(requested.as_deref(), show_hidden))
            .await
            .map_err(|_| ApiError::internal("filesystem browse task failed"))?
            .map_err(|err| ApiError::from_fs(&err))?;

    Ok(Json(listing))
}

pub async fn create_fs_directory(
    session: AuthenticatedSession,
    Json(request): Json<CreateDirectoryRequest>,
) -> Result<(StatusCode, Json<CreateDirectoryResponse>), ApiError> {
    session.require_untargeted(Permission::HostFsMkdir)?;
    let path =
        task::spawn_blocking(move || fs_browse::create_directory(&request.parent, &request.name))
            .await
            .map_err(|_| ApiError::internal("filesystem directory creation task failed"))?
            .map_err(|err| ApiError::from_fs(&err))?;

    Ok((StatusCode::CREATED, Json(CreateDirectoryResponse { path })))
}

pub async fn list_vms(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Query(query): Query<VmCatalogQuery>,
) -> Result<Json<VmCatalogResponse>, ApiError> {
    let requested_project = query
        .project_id
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty())
        .map(ProjectId::new);
    if let Some(pid) = requested_project.as_ref() {
        session.require_project(Permission::ProjectVmRead, pid)?;
    }

    let store = Arc::clone(&context.store);
    let harnesses = Arc::clone(&context.harnesses);
    let permissions = Arc::clone(&session.permissions);
    let owned_vm_ids = context.manager_vms.owned_vm_ids().await;
    let workspaces_root = context.manager_vms.workspaces_root();

    let catalog = task::spawn_blocking(move || -> Result<VmCatalogResponse, ApiError> {
        let projects = store.list_projects().map_err(ApiError::from_store)?;
        let worktrees = store.list_all_worktrees().map_err(ApiError::from_store)?;
        let allow_host_shell = match requested_project.as_ref() {
            Some(pid) => permissions.allows_project(Permission::ProjectShellLocal, pid),
            None => {
                permissions.allows_any_project(Permission::ProjectShellLocal)
                    || permissions.allows_untargeted(Permission::HostShellUse)
            }
        };
        let allowed_paths = match requested_project {
            Some(pid) => match projects.iter().find(|project| project.id == pid) {
                Some(project) if project.source_kind == ProjectSourceKind::ManagedGit => Some(
                    worktrees
                        .iter()
                        .filter(|wt| wt.project_id == project.id)
                        .map(|wt| wt.path.clone())
                        .collect(),
                ),
                Some(project) => {
                    let mut paths = vec![project.root_path.clone()];
                    paths.extend(
                        worktrees
                            .iter()
                            .filter(|wt| wt.project_id == project.id)
                            .map(|wt| wt.path.clone()),
                    );
                    Some(paths)
                }
                None => Some(Vec::new()),
            },
            None => None,
        };
        let project_roots = ProjectRoots::from_root_paths(
            projects.iter().map(|project| project.root_path.as_str()),
        );
        let mut catalog = vms::discover_terminal_catalog(
            allowed_paths.as_deref(),
            &project_roots,
            &harnesses,
            &owned_vm_ids,
            &workspaces_root,
        );
        if !allow_host_shell {
            catalog.host_shell = None;
        }
        let can_use_scratch = permissions.allows_untargeted(Permission::HostScratchUse);
        catalog.running.retain(|vm| {
            if vm.scratch.is_some() {
                return can_use_scratch;
            }
            find_vm_owner_project_id(vm.project_path.as_deref(), &projects, &worktrees)
                .is_some_and(|pid| permissions.allows_project(Permission::ProjectVmRead, &pid))
        });
        Ok(catalog)
    })
    .await
    .map_err(|_| ApiError::internal("VM catalog task failed"))??;

    Ok(Json(catalog))
}

pub async fn list_tabs(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Query(query): Query<TabsQuery>,
) -> Result<Json<Vec<TabSummary>>, ApiError> {
    let filter = query
        .project_id
        .filter(|id| !id.trim().is_empty())
        .map(ProjectId::new);
    if let Some(pid) = filter.as_ref() {
        let allowed = if pid.is_implicit_home() {
            session.allows_untargeted(Permission::HostShellUse)
        } else {
            session.allows_project(Permission::ProjectVmRead, pid)
                || session.allows_project(Permission::ProjectShellLocal, pid)
        };
        if !allowed {
            return Ok(Json(Vec::new()));
        }
    }
    let tabs = context
        .daemon
        .list_tabs(filter.as_ref())
        .await
        .map_err(|err| ApiError::from_daemon(&err))?;
    Ok(Json(
        tabs.into_iter()
            .filter(|tab| session.can_read_tab(tab))
            .map(tab_to_summary)
            .collect(),
    ))
}

pub(crate) fn require_worktree_write_if_creating(
    session: &AuthenticatedSession,
    project_id: &ProjectId,
    create_worktree: bool,
    branch: Option<&str>,
) -> Result<(), ApiError> {
    if create_worktree || branch.is_some_and(|value| !value.trim().is_empty()) {
        session.require_project(Permission::ProjectWorktreesWrite, project_id)?;
    }
    Ok(())
}

async fn open_tab_launch(
    session: AuthenticatedSession,
    context: Arc<ServerContext>,
    pid: ProjectId,
    entrypoint: Option<String>,
    worktree: SessionWorktreeOptions,
    cols: u16,
    rows: u16,
) -> Result<(StatusCode, Json<OpenTabResponse>), ApiError> {
    session.require_project(Permission::ProjectVmUse, &pid)?;
    require_worktree_write_if_creating(
        &session,
        &pid,
        worktree.create_worktree,
        worktree.branch.as_deref(),
    )?;
    let (normalized, label) = normalize_entrypoint(&context.harnesses, entrypoint.as_deref())?;
    ensure_entrypoint_allowed_async(&context.store, &context.harnesses, normalized.as_deref())
        .await?;
    let size = clamp_terminal_size(cols, rows)?;
    let can_run_host_login = session.allows_untargeted(Permission::HostHarnessesManage);
    ensure_entrypoint_authenticated_for_api(&context, normalized.as_deref(), can_run_host_login)
        .await?;
    let policy = McpAccessPolicy::bound(
        session.session.role_id,
        Some(session.session.link_id),
        Arc::clone(&session.permissions),
    );
    let allow_create_worktree = session.require_project(Permission::ProjectWorktreesWrite, &pid);
    let opened = launch_project_tab(
        context,
        pid,
        ProjectTabLaunch::Vm {
            entrypoint: normalized,
            label,
        },
        worktree,
        allow_create_worktree,
        size,
        Some(policy),
    )
    .await?;
    Ok(open_tab_response(StatusCode::CREATED, opened))
}

pub async fn open_tab(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
    Json(payload): Json<OpenTabRequest>,
) -> Result<(StatusCode, Json<OpenTabResponse>), ApiError> {
    let pid = ProjectId::new(project_id);

    match payload {
        OpenTabRequest::Launch {
            entrypoint,
            worktree_id,
            branch,
            create_worktree,
            cols,
            rows,
        } => {
            open_tab_launch(
                session,
                context,
                pid,
                entrypoint,
                SessionWorktreeOptions {
                    worktree_id,
                    branch,
                    create_worktree,
                },
                cols,
                rows,
            )
            .await
        }
        OpenTabRequest::Attach { vm_id, cols, rows } => {
            session.require_project(Permission::ProjectVmUse, &pid)?;
            let trimmed = validate_vm_id(&vm_id)?;
            let size = clamp_terminal_size(cols, rows)?;
            let policy = McpAccessPolicy::bound(
                session.session.role_id,
                Some(session.session.link_id),
                Arc::clone(&session.permissions),
            );
            complete_detached(async move {
                let lifecycle_guard = context.project_lifecycle_lock.lock().await;
                let project = load_project(&context, &pid).await?;
                verify_project_vm(&context, &trimmed, &project).await?;
                let spec = LaunchSpec::AttachVm {
                    owner: TabOwner::Project(pid.clone()),
                    vm_id: trimmed.clone(),
                    label: short_vm_label(&trimmed),
                };
                let open = open_reserved_project_tab(&context, spec, size, Some(&policy));
                let result = open_vm_attach_tab_once(&context, trimmed, Some(pid), open).await;
                drop(lifecycle_guard);
                result
            })
            .await
        }
        OpenTabRequest::Local {
            worktree_id,
            branch,
            create_worktree,
            cols,
            rows,
        } => {
            session.require_project(Permission::ProjectShellLocal, &pid)?;
            require_worktree_write_if_creating(&session, &pid, create_worktree, branch.as_deref())?;
            let size = clamp_terminal_size(cols, rows)?;
            let allow_create_worktree =
                session.require_project(Permission::ProjectWorktreesWrite, &pid);
            let opened = launch_project_tab(
                context,
                pid,
                ProjectTabLaunch::LocalShell,
                SessionWorktreeOptions {
                    worktree_id,
                    branch,
                    create_worktree,
                },
                allow_create_worktree,
                size,
                None,
            )
            .await?;
            Ok(open_tab_response(StatusCode::CREATED, opened))
        }
    }
}

enum ProjectTabLaunch {
    Vm {
        entrypoint: Option<String>,
        label: String,
    },
    LocalShell,
}

struct SessionWorktreeOptions {
    worktree_id: Option<String>,
    branch: Option<String>,
    create_worktree: bool,
}

async fn launch_project_tab(
    context: Arc<ServerContext>,
    pid: ProjectId,
    launch: ProjectTabLaunch,
    worktree: SessionWorktreeOptions,
    allow_create_worktree: Result<(), ApiError>,
    size: TerminalSize,
    policy: Option<McpAccessPolicy>,
) -> Result<TabMeta, ApiError> {
    complete_detached(async move {
        let lifecycle_guard = context.project_lifecycle_lock.lock().await;
        let project = load_project(&context, &pid).await?;
        let is_local_shell = matches!(launch, ProjectTabLaunch::LocalShell);
        let resolved = resolve_session_workdir(
            &context,
            &project,
            worktree,
            allow_create_worktree,
            is_local_shell,
            &lifecycle_guard,
        )
        .await?;
        let spec = match launch {
            ProjectTabLaunch::Vm { entrypoint, label } => LaunchSpec::LaunchVm {
                owner: TabOwner::Project(pid),
                workdir: resolved.workdir,
                git_repo_dir: resolved.git_repo_dir,
                entrypoint,
                label,
            },
            ProjectTabLaunch::LocalShell => LaunchSpec::LocalShell {
                project_id: pid,
                project_path: resolved.workdir,
                label: beamshift_core::host_shell::host_shell_name(),
            },
        };
        let opened = open_reserved_project_tab(&context, spec, size, policy.as_ref()).await;
        if opened.is_err()
            && let Some(rollback) = resolved.worktree_rollback
        {
            worktrees_api::rollback_created_session_worktree(&context, &project, rollback).await;
        }
        drop(lifecycle_guard);
        opened
    })
    .await
}

async fn load_project(
    context: &ServerContext,
    project_id: &ProjectId,
) -> Result<Project, ApiError> {
    let store = Arc::clone(&context.store);
    let lookup_id = project_id.clone();
    task::spawn_blocking(move || store.get_explicit_project(&lookup_id))
        .await
        .map_err(|_| ApiError::internal("storage task failed"))?
        .map_err(ApiError::from_store)?
        .ok_or_else(|| ApiError::not_found("project_not_found", "Project not found."))
}

struct ResolvedSessionWorkdir {
    workdir: String,
    git_repo_dir: Option<PathBuf>,
    worktree_rollback: Option<worktrees_api::SessionWorktreeRollback>,
}

async fn resolve_tab_worktree(
    context: &ServerContext,
    project: &Project,
    options: SessionWorktreeOptions,
    allow_create_worktree: Result<(), ApiError>,
    is_local_shell: bool,
    lifecycle_guard: &tokio::sync::MutexGuard<'_, ()>,
) -> Result<worktrees_api::SessionWorktree, ApiError> {
    if is_local_shell {
        worktrees_api::resolve_or_create_for_local_shell(
            context,
            project,
            options.worktree_id,
            options.branch,
            options.create_worktree,
            allow_create_worktree,
            lifecycle_guard,
        )
        .await
    } else {
        worktrees_api::resolve_or_create_for_session(
            context,
            project,
            options.worktree_id,
            options.branch,
            options.create_worktree,
            allow_create_worktree,
            lifecycle_guard,
        )
        .await
    }
}

async fn resolve_local_session_workdir(
    context: &ServerContext,
    project: &Project,
    options: SessionWorktreeOptions,
    allow_create_worktree: Result<(), ApiError>,
    is_local_shell: bool,
    lifecycle_guard: &tokio::sync::MutexGuard<'_, ()>,
) -> Result<ResolvedSessionWorkdir, ApiError> {
    let has_wt_opt = options
        .worktree_id
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty())
        || options
            .branch
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
        || options.create_worktree;
    if !has_wt_opt {
        if !is_local_shell {
            session_mutex::enforce_session_mutex(context, project, SessionLaunchKind::Manual)
                .await?;
        }
        return Ok(ResolvedSessionWorkdir {
            workdir: project.root_path.clone(),
            git_repo_dir: None,
            worktree_rollback: None,
        });
    }
    let project_for_git = project.clone();
    let backend =
        task::spawn_blocking(move || git_repos::resolve_project_worktree_backend(&project_for_git))
            .await
            .map_err(|_| ApiError::internal("git repository lookup task failed"))?
            .ok_or_else(|| {
                ApiError::bad_request(
                    "worktrees_not_supported",
                    "Worktrees require a Git-backed or .repo manifest project.",
                )
            })?;
    if !is_local_shell {
        session_mutex::enforce_session_mutex(context, project, SessionLaunchKind::Managed).await?;
    }
    let session_wt = resolve_tab_worktree(
        context,
        project,
        options,
        allow_create_worktree,
        is_local_shell,
        lifecycle_guard,
    )
    .await?;
    Ok(ResolvedSessionWorkdir {
        workdir: session_wt.worktree.path,
        git_repo_dir: backend.vm_git_mount_dir(),
        worktree_rollback: session_wt.rollback,
    })
}

async fn resolve_session_workdir(
    context: &ServerContext,
    project: &Project,
    options: SessionWorktreeOptions,
    allow_create_worktree: Result<(), ApiError>,
    is_local_shell: bool,
    lifecycle_guard: &tokio::sync::MutexGuard<'_, ()>,
) -> Result<ResolvedSessionWorkdir, ApiError> {
    match project.source_kind {
        ProjectSourceKind::Local => {
            resolve_local_session_workdir(
                context,
                project,
                options,
                allow_create_worktree,
                is_local_shell,
                lifecycle_guard,
            )
            .await
        }
        ProjectSourceKind::ManagedGit => {
            let bare_repo = project.managed_git_dir().ok_or_else(|| {
                ApiError::bad_request(
                    "worktrees_not_supported",
                    "Worktrees require a Git-backed project.",
                )
            })?;
            if !is_local_shell
                && (options.create_worktree
                    || options
                        .branch
                        .as_deref()
                        .is_some_and(|value| !value.trim().is_empty()))
            {
                session_mutex::enforce_session_mutex(context, project, SessionLaunchKind::Managed)
                    .await?;
            }
            let session_wt = resolve_tab_worktree(
                context,
                project,
                options,
                allow_create_worktree,
                is_local_shell,
                lifecycle_guard,
            )
            .await?;
            if !is_local_shell
                && !session_wt.worktree.is_primary
                && let Err(err) = session_mutex::enforce_session_mutex(
                    context,
                    project,
                    SessionLaunchKind::Managed,
                )
                .await
            {
                if let Some(rollback) = session_wt.rollback {
                    worktrees_api::rollback_created_session_worktree(context, project, rollback)
                        .await;
                }
                return Err(err);
            }
            Ok(ResolvedSessionWorkdir {
                workdir: session_wt.worktree.path,
                git_repo_dir: Some(bare_repo.to_path_buf()),
                worktree_rollback: session_wt.rollback,
            })
        }
    }
}

pub async fn open_scratch_tab(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Json(payload): Json<OpenScratchTabRequest>,
) -> Result<(StatusCode, Json<OpenTabResponse>), ApiError> {
    session.require_untargeted(Permission::HostScratchUse)?;
    match payload {
        OpenScratchTabRequest::Launch {
            entrypoint,
            cols,
            rows,
        } => {
            let (normalized, label) =
                normalize_entrypoint(&context.harnesses, entrypoint.as_deref())?;
            ensure_entrypoint_allowed_async(
                &context.store,
                &context.harnesses,
                normalized.as_deref(),
            )
            .await?;
            let size = clamp_terminal_size(cols, rows)?;
            let can_run_host_login = session.allows_untargeted(Permission::HostHarnessesManage);
            ensure_entrypoint_authenticated_for_api(
                &context,
                normalized.as_deref(),
                can_run_host_login,
            )
            .await?;
            let opened = launch_scratch_tab(context, normalized, label, size).await?;
            Ok(open_tab_response(StatusCode::CREATED, opened))
        }
        OpenScratchTabRequest::Attach { vm_id, cols, rows } => {
            let valid_id = validate_vm_id(&vm_id)?;
            let size = clamp_terminal_size(cols, rows)?;
            complete_detached(async move {
                let open = attach_scratch_vm(Arc::clone(&context), valid_id.clone(), size);
                open_vm_attach_tab_once(&context, valid_id, None, open).await
            })
            .await
        }
    }
}

async fn open_vm_attach_tab_once(
    context: &ServerContext,
    vm_id: String,
    project_id: Option<ProjectId>,
    open: impl Future<Output = Result<TabMeta, ApiError>>,
) -> Result<(StatusCode, Json<OpenTabResponse>), ApiError> {
    let attach_guard = context.vm_attach_lock.lock().await;
    let response = match attached_vm_tab(&context.daemon, &vm_id, project_id.as_ref()).await? {
        Some(existing) => open_tab_response(StatusCode::OK, existing),
        None => open_tab_response(StatusCode::CREATED, open.await?),
    };
    drop(attach_guard);
    Ok(response)
}

async fn attached_vm_tab(
    daemon: &DaemonClient,
    vm_id: &str,
    project_id: Option<&ProjectId>,
) -> Result<Option<TabMeta>, ApiError> {
    Ok(daemon
        .list_tabs(project_id)
        .await
        .map_err(|err| ApiError::from_daemon(&err))?
        .into_iter()
        .find(|tab| {
            tab.owner.project_id() == project_id
                && tab.vm_id.as_deref() == Some(vm_id)
                && !matches!(tab.state, TabState::Exited { .. })
        }))
}

fn open_tab_response(status: StatusCode, tab: TabMeta) -> (StatusCode, Json<OpenTabResponse>) {
    (
        status,
        Json(OpenTabResponse {
            id: tab.id.into_inner(),
        }),
    )
}

pub async fn close_tab(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(tab_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let id = TabId::new(tab_id);
    let Some(tab) = context
        .daemon
        .get_tab(&id)
        .await
        .map_err(|err| ApiError::from_daemon(&err))?
    else {
        return Err(ApiError::not_found("tab_not_found", "Tab not found."));
    };
    session
        .require_tab_access(&tab)
        .map_err(|_| ApiError::not_found("tab_not_found", "Tab not found."))?;
    let closed = context
        .daemon
        .close_tab(&id)
        .await
        .map_err(|err| ApiError::from_daemon(&err))?;
    if !closed {
        return Err(ApiError::not_found("tab_not_found", "Tab not found."));
    }
    let scope = tab_change_scope(&tab.owner);
    context
        .bus
        .push(ChangeSignal::scoped(ChangeTopic::Tabs, scope));
    Ok(StatusCode::NO_CONTENT)
}

enum VmOwnerResolution {
    Project(ProjectId),
    Scratch(Option<PathBuf>),
    Unassigned,
    NotRunning,
}

fn find_vm_owner_project_id(
    project_path: Option<&str>,
    projects: &[Project],
    worktrees: &[ProjectWorktree],
) -> Option<ProjectId> {
    let vm_path = project_path?;
    let resolved_vm = resolve_existing_path(FsPath::new(vm_path)).ok();
    for project in projects {
        if project.source_kind == ProjectSourceKind::Local
            && paths_equivalent_with_resolved(
                FsPath::new(vm_path),
                resolved_vm.as_deref(),
                FsPath::new(&project.root_path),
            )
        {
            return Some(project.id.clone());
        }
    }
    for worktree in worktrees {
        if paths_equivalent_with_resolved(
            FsPath::new(vm_path),
            resolved_vm.as_deref(),
            FsPath::new(&worktree.path),
        ) {
            return Some(worktree.project_id.clone());
        }
    }
    None
}

async fn discard_scratch_dir_if_present(
    context: &ServerContext,
    scratch_dir: Option<PathBuf>,
) -> Result<Option<ScratchSummary>, ApiError> {
    match scratch_dir {
        Some(dir) => {
            let scratch_cleanup = Arc::clone(&context.scratch_cleanup);
            task::spawn_blocking(move || -> Option<ScratchSummary> {
                scratch_cleanup.discard_stopped_vm_dir(&dir)
            })
            .await
            .map_err(|_| ApiError::internal("VM stop task failed"))
        }
        None => Ok(None),
    }
}

pub async fn stop_vm(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(vm_id): Path<String>,
) -> Result<(StatusCode, Json<StopVmResponse>), ApiError> {
    let valid_id = validate_vm_id(&vm_id)?;
    if let Some(conv_id) = context.manager_vms.conversation_for_vm(&valid_id).await {
        let store = Arc::clone(&context.store);
        let conversation = task::spawn_blocking(move || store.get_conversation(conv_id))
            .await
            .map_err(|_| ApiError::internal("VM stop task failed"))?
            .map_err(ApiError::from_store)?;
        if let Some(conversation) = conversation {
            let allowed = match (conversation.kind, conversation.project_id.as_ref()) {
                (ConversationKind::Manager, Some(project_id)) => {
                    session.allows_project(Permission::ProjectManagerWrite, project_id)
                        || session.allows_project(Permission::ProjectVmStop, project_id)
                }
                (ConversationKind::Coding | ConversationKind::Subagent, Some(project_id)) => {
                    session.allows_project(Permission::ProjectVmStop, project_id)
                }
                (ConversationKind::Scratch, None) => {
                    session.allows_untargeted(Permission::HostScratchUse)
                }
                _ => false,
            };
            if !allowed {
                return Err(ApiError::not_found("vm_not_found", "VM is not running."));
            }
            if let Some(deleted_scratch) = stop_manager_vm_if_owned(
                &context.manager_vms,
                &context.manager_runner,
                &context.mcp_auth,
                &context.agentd,
                &context.bus,
                Some(&context.scratch_cleanup),
                &valid_id,
            )
            .await?
            {
                return Ok((StatusCode::OK, Json(StopVmResponse { deleted_scratch })));
            }
        }
    }
    let owner_resolution = resolve_daemon_vm_owner(&context, &valid_id).await?;
    let (tab_scope, scratch_dir) = match owner_resolution {
        VmOwnerResolution::Project(project_id) => {
            if !session.allows_project(Permission::ProjectVmStop, &project_id) {
                return Err(ApiError::not_found("vm_not_found", "VM is not running."));
            }
            (ChangeScope::Project(project_id), None)
        }
        VmOwnerResolution::Scratch(dir) => {
            if !session.allows_untargeted(Permission::HostScratchUse) {
                return Err(ApiError::not_found("vm_not_found", "VM is not running."));
            }
            (ChangeScope::Scratch, dir)
        }
        VmOwnerResolution::Unassigned => {
            if !session.allows_untargeted(Permission::HostVmsStop) {
                return Err(ApiError::not_found("vm_not_found", "VM is not running."));
            }
            (ChangeScope::HostDashboard, None)
        }
        VmOwnerResolution::NotRunning => {
            return Err(ApiError::not_found("vm_not_found", "VM is not running."));
        }
    };
    context
        .daemon
        .stop_vm(&valid_id)
        .await
        .map_err(|err| ApiError::from_daemon(&err))?;
    context.mcp_auth.revoke_vm(&valid_id).await;
    context.agentd.revoke_vm(&valid_id).await;
    context
        .bus
        .push(ChangeSignal::scoped(ChangeTopic::Tabs, tab_scope));
    let deleted_scratch = discard_scratch_dir_if_present(&context, scratch_dir).await?;
    Ok((StatusCode::OK, Json(StopVmResponse { deleted_scratch })))
}

async fn resolve_daemon_vm_owner(
    context: &ServerContext,
    vm_id: &str,
) -> Result<VmOwnerResolution, ApiError> {
    let vm_owners: Vec<TabOwner> = context
        .daemon
        .list_tabs(None)
        .await
        .map_err(|err| ApiError::from_daemon(&err))?
        .into_iter()
        .filter(|tab| tab.vm_id.as_deref() == Some(vm_id))
        .map(|tab| tab.owner)
        .collect();
    let store = Arc::clone(&context.store);
    let lookup_id = vm_id.to_owned();
    task::spawn_blocking(move || -> Result<VmOwnerResolution, ApiError> {
        if let Some(project_id) = vm_owners.iter().find_map(|owner| match owner {
            TabOwner::Project(pid) => Some(pid.clone()),
            TabOwner::Scratch(_) | TabOwner::HostLogin { .. } => None,
        }) {
            return Ok(VmOwnerResolution::Project(project_id));
        }
        let projects = store.list_projects().map_err(ApiError::from_store)?;
        let worktrees = store.list_all_worktrees().map_err(ApiError::from_store)?;
        let project_roots = ProjectRoots::from_root_paths(
            projects.iter().map(|project| project.root_path.as_str()),
        );
        if let Some(scratch_dir) = find_vm_scratch_dir(vm_owners, &lookup_id, &project_roots) {
            return Ok(VmOwnerResolution::Scratch(Some(scratch_dir)));
        }
        let Some(running_vm) = vms::find_running_vm(&lookup_id, &project_roots) else {
            return Ok(VmOwnerResolution::NotRunning);
        };
        if let Some(scratch) = running_vm.scratch {
            return Ok(VmOwnerResolution::Scratch(Some(PathBuf::from(
                scratch.path,
            ))));
        }
        match find_vm_owner_project_id(running_vm.project_path.as_deref(), &projects, &worktrees) {
            Some(project_id) => Ok(VmOwnerResolution::Project(project_id)),
            None => Ok(VmOwnerResolution::Unassigned),
        }
    })
    .await
    .map_err(|_| ApiError::internal("VM stop task failed"))?
}

pub(crate) async fn stop_manager_vm_if_owned(
    manager_vms: &ManagerVmPool,
    manager_runner: &ManagerRunner,
    mcp_auth: &McpTokenBroker,
    agentd: &AgentdBroker,
    bus: &ChangeHub,
    scratch_cleanup: Option<&Arc<crate::scratch_cleanup::ScratchCleanup>>,
    vm_id: &str,
) -> Result<Option<Option<ScratchSummary>>, ApiError> {
    let Some(conv_id) = manager_vms.conversation_for_vm(vm_id).await else {
        return Ok(None);
    };
    let scope = manager_vms.conversation_change_scope(conv_id).await;
    let (outcome, deleted_scratch) = manager_runner
        .stop_owning_vm(conv_id, vm_id, scratch_cleanup)
        .await;
    match outcome {
        StopOwningVmOutcome::Stopped => {
            mcp_auth.revoke_vm(vm_id).await;
            agentd.revoke_vm(vm_id).await;
            if let Some(scope) = scope {
                bus.push(ChangeSignal::scoped(ChangeTopic::Tabs, scope));
            }
            Ok(Some(deleted_scratch))
        }
        StopOwningVmOutcome::NotOwned => Ok(None),
        StopOwningVmOutcome::EvictionFailed => {
            mcp_auth.revoke_vm(vm_id).await;
            agentd.revoke_vm(vm_id).await;
            Err(ApiError::internal(format!("Failed to stop VM {vm_id}.")))
        }
    }
}

fn headless_vm_attach_error() -> ApiError {
    ApiError::conflict(
        "headless_vm_not_attachable",
        "Headless session VMs cannot be attached as terminal tabs.",
    )
}

async fn verify_project_vm(
    context: &ServerContext,
    vm_id: &str,
    project: &Project,
) -> Result<(), ApiError> {
    let owned_vm_ids = context.manager_vms.owned_vm_ids().await;
    let owner_conv_id = context.manager_vms.conversation_for_vm(vm_id).await;
    let workspaces_root = context.manager_vms.workspaces_root();
    let store = Arc::clone(&context.store);
    let lookup_id = vm_id.to_owned();
    let project_owned = project.clone();
    task::spawn_blocking(move || -> Result<(), ApiError> {
        if let Some(conv_id) = owner_conv_id {
            let matches_project = store
                .get_conversation(conv_id)
                .map_err(ApiError::from_store)?
                .is_some_and(|conv| conv.project_id.as_ref() == Some(&project_owned.id));
            return Err(if matches_project {
                headless_vm_attach_error()
            } else {
                ApiError::not_found("vm_not_found", "VM is not running.")
            });
        }
        let project_roots = load_project_roots(&store).map_err(ApiError::from_store)?;
        let resolved_workspaces_root = resolve_existing_path(&workspaces_root).ok();
        let vm = vms::find_running_vm_record(&lookup_id, &project_roots)
            .ok_or_else(|| ApiError::not_found("vm_not_found", "VM is not running."))?;
        if vm.scratch.is_some() {
            return Err(ApiError::not_found("vm_not_found", "VM is not running."));
        }
        let Some(vm_path) = vm.project_path.as_deref() else {
            return Err(ApiError::not_found("vm_not_found", "VM is not running."));
        };
        if vms::is_path_under_dir(
            vm_path,
            &workspaces_root,
            resolved_workspaces_root.as_deref(),
        ) {
            return Err(ApiError::not_found("vm_not_found", "VM is not running."));
        }
        let resolved_vm = resolve_existing_path(FsPath::new(vm_path))
            .map_err(|_| ApiError::not_found("vm_not_found", "VM is not running."))?;
        let matched_worktree = match project_owned.source_kind {
            ProjectSourceKind::Local => {
                let matches_primary = resolve_existing_path(FsPath::new(&project_owned.root_path))
                    .is_ok_and(|resolved_project| resolved_vm == resolved_project);
                if matches_primary {
                    None
                } else {
                    let worktrees = store
                        .list_worktrees(&project_owned.id)
                        .map_err(ApiError::from_store)?;
                    let Some(worktree) = worktrees.into_iter().find(|worktree| {
                        paths_equivalent_with_resolved(
                            FsPath::new(vm_path),
                            Some(&resolved_vm),
                            FsPath::new(&worktree.path),
                        )
                    }) else {
                        return Err(ApiError::not_found("vm_not_found", "VM is not running."));
                    };
                    Some(worktree.id)
                }
            }
            ProjectSourceKind::ManagedGit => {
                let worktrees = store
                    .list_worktrees(&project_owned.id)
                    .map_err(ApiError::from_store)?;
                let Some(worktree) = worktrees.into_iter().find(|worktree| {
                    paths_equivalent_with_resolved(
                        FsPath::new(vm_path),
                        Some(&resolved_vm),
                        FsPath::new(&worktree.path),
                    )
                }) else {
                    return Err(ApiError::not_found("vm_not_found", "VM is not running."));
                };
                Some(worktree.id)
            }
        };
        if vms::is_headless_managed_record(
            &vm,
            &owned_vm_ids,
            &workspaces_root,
            resolved_workspaces_root.as_deref(),
        ) {
            return Err(headless_vm_attach_error());
        }
        if let Some(worktree_id) = matched_worktree
            && let Err(err) = store.touch_worktree(&worktree_id)
        {
            warn!(worktree_id = %worktree_id, %err, "failed to touch attached worktree");
        }
        Ok(())
    })
    .await
    .map_err(|_| ApiError::internal("VM lookup task failed"))?
}

async fn attach_scratch_vm(
    context: Arc<ServerContext>,
    vm_id: String,
    size: TerminalSize,
) -> Result<TabMeta, ApiError> {
    let owned_vm_ids = context.manager_vms.owned_vm_ids().await;
    let owner_conv_id = context.manager_vms.conversation_for_vm(&vm_id).await;
    let workspaces_root = context.manager_vms.workspaces_root();
    let store = Arc::clone(&context.store);
    let lookup_id = vm_id.clone();
    let scratch = task::spawn_blocking(move || -> Result<ScratchSummary, ApiError> {
        if let Some(conv_id) = owner_conv_id {
            let is_scratch = store
                .get_conversation(conv_id)
                .map_err(ApiError::from_store)?
                .is_some_and(|conv| conv.kind == ConversationKind::Scratch);
            return Err(if is_scratch {
                headless_vm_attach_error()
            } else {
                ApiError::not_found("vm_not_found", "VM is not running.")
            });
        }
        let project_roots = load_project_roots(&store).map_err(ApiError::from_store)?;
        let resolved_workspaces_root = resolve_existing_path(&workspaces_root).ok();
        let vm = vms::find_running_vm_record(&lookup_id, &project_roots)
            .ok_or_else(|| ApiError::not_found("vm_not_found", "VM is not running."))?;
        let Some(scratch) = vm.scratch.clone() else {
            return Err(ApiError::not_found("vm_not_found", "VM is not running."));
        };
        if vms::is_headless_managed_record(
            &vm,
            &owned_vm_ids,
            &workspaces_root,
            resolved_workspaces_root.as_deref(),
        ) {
            return Err(headless_vm_attach_error());
        }
        Ok(scratch)
    })
    .await
    .map_err(|_| ApiError::internal("VM lookup task failed"))??;
    let label = short_vm_label(&vm_id);
    let spec = LaunchSpec::AttachVm {
        owner: TabOwner::Scratch(ScratchSession {
            name: scratch.name,
            dir: PathBuf::from(scratch.path),
        }),
        vm_id,
        label,
    };
    open_terminal_tab(context, spec, size, None).await
}

fn find_vm_scratch_dir(
    vm_owners: Vec<TabOwner>,
    vm_id: &str,
    project_roots: &ProjectRoots,
) -> Option<PathBuf> {
    if vm_owners
        .iter()
        .any(|owner| matches!(owner, TabOwner::Project(_)))
    {
        return None;
    }
    let tab_scratch_dir = vm_owners.into_iter().find_map(|owner| match owner {
        TabOwner::Scratch(session) => Some(session.dir),
        TabOwner::Project(_) | TabOwner::HostLogin { .. } => None,
    });
    tab_scratch_dir.or_else(|| {
        vms::find_running_vm(vm_id, project_roots)
            .and_then(|vm| vm.scratch)
            .map(|summary| PathBuf::from(summary.path))
    })
}

pub(crate) fn clamp_terminal_size(cols: u16, rows: u16) -> Result<TerminalSize, ApiError> {
    TerminalSize::new(cols.clamp(2, 500), rows.clamp(2, 200))
        .or_else(|| TerminalSize::new(DEFAULT_COLS, DEFAULT_ROWS))
        .ok_or_else(|| ApiError::bad_request("invalid_size", "Invalid terminal dimensions."))
}

fn normalize_entrypoint(
    harnesses: &HarnessPolicy,
    raw: Option<&str>,
) -> Result<(Option<String>, String), ApiError> {
    if harnesses
        .classify_terminal_entrypoint(raw)
        .map_err(InvalidEntrypoint::into_api_error)?
        .is_some()
    {
        let trimmed = raw.map_or("", str::trim);
        Ok((Some(trimmed.to_owned()), trimmed.to_owned()))
    } else {
        Ok((None, String::from("shell")))
    }
}

#[cfg(test)]
pub(crate) mod tests;

fn validate_vm_id(raw: &str) -> Result<String, ApiError> {
    VmId::parse(raw.trim()).map(VmId::into_inner).map_err(|err| {
        let message = match err {
            VmIdError::Empty => String::from("VM identifier must not be empty."),
            VmIdError::TooLong => format!(
                "VM identifier must be at most {} characters.",
                VmId::MAX_LEN
            ),
            VmIdError::LeadingDash => String::from("VM identifier must not start with '-'."),
            VmIdError::InvalidCharacter => String::from(
                "VM identifier must contain only ASCII letters, digits, dashes, or underscores.",
            ),
        };
        ApiError::bad_request("invalid_vm_id", message)
    })
}

fn short_vm_label(vm_id: &str) -> String {
    let short: String = vm_id.chars().take(8).collect();
    format!("vm {short}")
}

fn validate_project_name(raw: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ApiError::bad_request(
            "empty_name",
            "Project name cannot be empty.",
        ));
    }
    if trimmed.chars().count() > MAX_PROJECT_NAME_CHARS {
        return Err(ApiError::bad_request(
            "name_too_long",
            format!("Project name must be at most {MAX_PROJECT_NAME_CHARS} characters."),
        ));
    }
    Ok(trimmed.to_owned())
}

fn project_has_managed_files(
    data_dir: &FsPath,
    store: &beamshift_store::SqliteStore,
    project: &Project,
) -> bool {
    if project.source_kind == ProjectSourceKind::ManagedGit {
        return true;
    }
    store
        .list_worktrees(&project.id)
        .is_ok_and(|list| !list.is_empty())
        || git_repos::managed_project_worktrees_dir_has_entries(data_dir, &project.id)
}

fn project_to_record(project: Project, has_managed_files: bool) -> ProjectRecord {
    let git_backed = git_repos::resolve_project_worktree_backend(&project).is_some();
    let source_kind = match project.source_kind {
        ProjectSourceKind::Local => ProjectSourceKindWire::Local,
        ProjectSourceKind::ManagedGit => ProjectSourceKindWire::ManagedGit,
    };
    ProjectRecord {
        id: project.id.into_inner(),
        name: project.name,
        root_path: project.root_path,
        source_kind,
        remote_url: project.remote_url,
        git_backed,
        has_managed_files,
        created_at: project.created_at,
        updated_at: project.updated_at,
    }
}

pub(crate) fn tab_to_summary(tab: TabMeta) -> TabSummary {
    let kind = match tab.kind {
        TabKind::Vm => TabKindWire::Vm,
        TabKind::Local => TabKindWire::Local,
    };
    let state = match tab.state {
        TabState::Booting => TabStateWire::Booting,
        TabState::Running => TabStateWire::Running,
        TabState::Exited { code } => TabStateWire::Exited { code },
    };
    let owner = match tab.owner {
        TabOwner::Project(project_id) if project_id.is_implicit_home() => {
            TabOwnerWire::HomeTerminal
        }
        TabOwner::Project(project_id) => TabOwnerWire::Project {
            project_id: project_id.into_inner(),
        },
        TabOwner::Scratch(session) => scratch::summarize_scratch_session(&session)
            .map_or(TabOwnerWire::Unknown, TabOwnerWire::Scratch),
        TabOwner::HostLogin { harness } => TabOwnerWire::HostLogin { harness },
    };
    TabSummary {
        id: tab.id.into_inner(),
        owner,
        kind,
        label: tab.label,
        entrypoint: tab.entrypoint,
        vm_id: tab.vm_id,
        workdir: tab.workdir,
        title: tab.title,
        state,
        created_at: tab.created_at,
    }
}
