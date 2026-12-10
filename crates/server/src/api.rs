// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use beamshift_contracts::{
    ApiErrorResponse, CreateDirectoryRequest, CreateDirectoryResponse, CreateProjectRequest,
    FsBrowseResponse, OpenScratchTabRequest, OpenTabRequest, OpenTabResponse, ProjectRecord,
    ScratchSummary, StopVmResponse, TabKindWire, TabOwnerWire, TabStateWire, TabSummary,
    UpdateProjectRequest, VmCatalogResponse,
};
use beamshift_core::project::{NewProject, Project, ProjectId, ProjectStore, ProjectUpdate};
use beamshift_core::terminal::{
    LaunchSpec, ScratchSession, TabId, TabKind, TabMeta, TabOwner, TabState, TerminalSize,
};
use beamshift_daemon::client::{DaemonClient, DaemonClientError};
use beamshift_daemon::protocol::DaemonErrorWire;
use beamshift_store::StoreError;
use serde::Deserialize;
use tokio::task;
use tracing::error;
use uuid::Uuid;

use crate::fs_browse::{self, FsBrowseError};
use crate::routes::ServerContext;
use crate::scratch::{self, ProjectRoots, ScratchError};
use crate::scratch_cleanup::load_project_roots;
use crate::tab_launch::{complete_detached, launch_scratch_tab, open_terminal_tab};
use crate::vms;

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

pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl ApiError {
    fn bad_request(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code,
            message: message.into(),
        }
    }

    fn not_found(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            code,
            message: message.into(),
        }
    }

    fn forbidden(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            code,
            message: message.into(),
        }
    }

    fn conflict(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            code,
            message: message.into(),
        }
    }

    fn unavailable(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            code,
            message: message.into(),
        }
    }

    pub(crate) fn internal(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            code: "internal_error",
            message: message.into(),
        }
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
            FsBrowseError::PermissionDenied { .. } => {
                Self::forbidden("permission_denied", err.to_string())
            }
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

    fn from_store(err: StoreError) -> Self {
        match err {
            StoreError::DuplicateRootPath { .. } => {
                Self::conflict("duplicate_root_path", "A project already uses this folder.")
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
        (
            self.status,
            Json(ApiErrorResponse {
                code: self.code.to_owned(),
                message: self.message,
            }),
        )
            .into_response()
    }
}

pub async fn list_projects(
    State(context): State<Arc<ServerContext>>,
) -> Result<Json<Vec<ProjectRecord>>, ApiError> {
    let store = Arc::clone(&context.store);
    let projects = task::spawn_blocking(move || store.list_projects())
        .await
        .map_err(|_| ApiError::internal("storage task failed"))?
        .map_err(ApiError::from_store)?;

    let records = projects.into_iter().map(project_to_record).collect();
    Ok(Json(records))
}

pub async fn create_project(
    State(context): State<Arc<ServerContext>>,
    Json(payload): Json<CreateProjectRequest>,
) -> Result<(StatusCode, Json<ProjectRecord>), ApiError> {
    let name = validate_project_name(&payload.name)?;
    let raw_path = payload.root_path;
    let scratch_cleanup = Arc::clone(&context.scratch_cleanup);

    let created = task::spawn_blocking(move || -> Result<Project, ApiError> {
        scratch_cleanup.update_project_roots(|store| {
            let canonical = fs_browse::validate_project_directory(&raw_path)
                .map_err(|err| ApiError::from_fs(&err))?;
            let input = NewProject {
                id: ProjectId::new(Uuid::new_v4().to_string()),
                name,
                root_path: canonical,
            };
            store.create_project(&input).map_err(ApiError::from_store)
        })
    })
    .await
    .map_err(|_| ApiError::internal("storage task failed"))??;

    Ok((StatusCode::CREATED, Json(project_to_record(created))))
}

pub async fn update_project(
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<String>,
    Json(payload): Json<UpdateProjectRequest>,
) -> Result<StatusCode, ApiError> {
    let name = validate_project_name(&payload.name)?;
    let raw_path = payload.root_path;
    let scratch_cleanup = Arc::clone(&context.scratch_cleanup);
    let project_id = ProjectId::new(id);

    let updated = task::spawn_blocking(move || -> Result<Option<Project>, ApiError> {
        scratch_cleanup.update_project_roots(|store| {
            let canonical = fs_browse::validate_project_directory(&raw_path)
                .map_err(|err| ApiError::from_fs(&err))?;
            let input = ProjectUpdate {
                id: project_id,
                name,
                root_path: canonical,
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
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let store = Arc::clone(&context.store);
    let project_id = ProjectId::new(id);

    let deleted = task::spawn_blocking(move || store.delete_project(&project_id))
        .await
        .map_err(|_| ApiError::internal("storage task failed"))?
        .map_err(ApiError::from_store)?;

    if !deleted {
        return Err(ApiError::not_found(
            "project_not_found",
            "Project not found.",
        ));
    }

    Ok(StatusCode::NO_CONTENT)
}

pub async fn browse_fs(
    Query(query): Query<BrowseQuery>,
) -> Result<Json<FsBrowseResponse>, ApiError> {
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
    Json(request): Json<CreateDirectoryRequest>,
) -> Result<(StatusCode, Json<CreateDirectoryResponse>), ApiError> {
    let path =
        task::spawn_blocking(move || fs_browse::create_directory(&request.parent, &request.name))
            .await
            .map_err(|_| ApiError::internal("filesystem directory creation task failed"))?
            .map_err(|err| ApiError::from_fs(&err))?;

    Ok((StatusCode::CREATED, Json(CreateDirectoryResponse { path })))
}

pub async fn list_vms(
    State(context): State<Arc<ServerContext>>,
    Query(query): Query<VmCatalogQuery>,
) -> Result<Json<VmCatalogResponse>, ApiError> {
    let store = Arc::clone(&context.store);
    let project_id = query.project_id;

    let catalog = task::spawn_blocking(move || -> Result<VmCatalogResponse, ApiError> {
        let project_path = match project_id {
            Some(id) if !id.trim().is_empty() => store
                .get_project(&ProjectId::new(id))
                .map_err(ApiError::from_store)?
                .map(|project| project.root_path),
            _ => None,
        };
        let project_roots = load_project_roots(&store).map_err(ApiError::from_store)?;
        Ok(vms::discover_catalog(
            project_path.as_deref(),
            &project_roots,
        ))
    })
    .await
    .map_err(|_| ApiError::internal("VM catalog task failed"))??;

    Ok(Json(catalog))
}

pub async fn list_tabs(
    State(context): State<Arc<ServerContext>>,
    Query(query): Query<TabsQuery>,
) -> Result<Json<Vec<TabSummary>>, ApiError> {
    let filter = query
        .project_id
        .filter(|id| !id.trim().is_empty())
        .map(ProjectId::new);
    let tabs = context
        .daemon
        .list_tabs(filter.as_ref())
        .await
        .map_err(|err| ApiError::from_daemon(&err))?;
    Ok(Json(tabs.into_iter().map(tab_to_summary).collect()))
}

pub async fn open_tab(
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
    Json(payload): Json<OpenTabRequest>,
) -> Result<(StatusCode, Json<OpenTabResponse>), ApiError> {
    let store = Arc::clone(&context.store);
    let pid = ProjectId::new(project_id);
    let pid_for_lookup = pid.clone();

    let project = task::spawn_blocking(move || store.get_project(&pid_for_lookup))
        .await
        .map_err(|_| ApiError::internal("storage task failed"))?
        .map_err(ApiError::from_store)?
        .ok_or_else(|| ApiError::not_found("project_not_found", "Project not found."))?;

    let (spec, cols, rows) = match payload {
        OpenTabRequest::Launch {
            entrypoint,
            cols,
            rows,
        } => {
            let (normalized, label) = normalize_entrypoint(entrypoint.as_deref())?;
            (
                LaunchSpec::LaunchVm {
                    owner: TabOwner::Project(pid),
                    workdir: project.root_path,
                    entrypoint: normalized,
                    label,
                },
                cols,
                rows,
            )
        }
        OpenTabRequest::Attach { vm_id, cols, rows } => {
            let trimmed = validate_vm_id(&vm_id)?;
            let size = clamp_terminal_size(cols, rows)?;
            verify_project_vm(&context, &trimmed, &project.root_path).await?;
            let spec = LaunchSpec::AttachVm {
                owner: TabOwner::Project(pid.clone()),
                vm_id: trimmed.clone(),
                label: short_vm_label(&trimmed),
            };
            let open = open_terminal_tab(Arc::clone(&context), spec, size);
            return complete_detached(open_vm_attach_tab_once(context, trimmed, Some(pid), open))
                .await;
        }
        OpenTabRequest::Local { cols, rows } => (
            LaunchSpec::LocalShell {
                project_id: pid,
                project_path: project.root_path,
                label: beamshift_pty::host_shell_name(),
            },
            cols,
            rows,
        ),
    };

    let size = clamp_terminal_size(cols, rows)?;

    let opened = open_terminal_tab(context, spec, size).await?;
    Ok(open_tab_response(StatusCode::CREATED, opened))
}

pub async fn open_scratch_tab(
    State(context): State<Arc<ServerContext>>,
    Json(payload): Json<OpenScratchTabRequest>,
) -> Result<(StatusCode, Json<OpenTabResponse>), ApiError> {
    match payload {
        OpenScratchTabRequest::Launch {
            entrypoint,
            cols,
            rows,
        } => {
            let (normalized, label) = normalize_entrypoint(entrypoint.as_deref())?;
            let size = clamp_terminal_size(cols, rows)?;
            let opened = launch_scratch_tab(context, normalized, label, size).await?;
            Ok(open_tab_response(StatusCode::CREATED, opened))
        }
        OpenScratchTabRequest::Attach { vm_id, cols, rows } => {
            let valid_id = validate_vm_id(&vm_id)?;
            let size = clamp_terminal_size(cols, rows)?;
            let open = attach_scratch_vm(Arc::clone(&context), valid_id.clone(), size);
            complete_detached(open_vm_attach_tab_once(context, valid_id, None, open)).await
        }
    }
}

async fn open_vm_attach_tab_once(
    context: Arc<ServerContext>,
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
    State(context): State<Arc<ServerContext>>,
    Path(tab_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let closed = context
        .daemon
        .close_tab(&TabId::new(tab_id))
        .await
        .map_err(|err| ApiError::from_daemon(&err))?;
    if !closed {
        return Err(ApiError::not_found("tab_not_found", "Tab not found."));
    }
    Ok(StatusCode::NO_CONTENT)
}

pub async fn stop_vm(
    State(context): State<Arc<ServerContext>>,
    Path(vm_id): Path<String>,
) -> Result<(StatusCode, Json<StopVmResponse>), ApiError> {
    let valid_id = validate_vm_id(&vm_id)?;
    let vm_owners: Vec<TabOwner> = context
        .daemon
        .list_tabs(None)
        .await
        .map_err(|err| ApiError::from_daemon(&err))?
        .into_iter()
        .filter(|tab| tab.vm_id.as_deref() == Some(valid_id.as_str()))
        .map(|tab| tab.owner)
        .collect();
    let store = Arc::clone(&context.store);
    let lookup_id = valid_id.clone();
    let scratch_dir = task::spawn_blocking(move || -> Result<Option<PathBuf>, ApiError> {
        let project_roots = load_project_roots(&store).map_err(ApiError::from_store)?;
        Ok(find_vm_scratch_dir(vm_owners, &lookup_id, &project_roots))
    })
    .await
    .map_err(|_| ApiError::internal("VM stop task failed"))??;
    context
        .daemon
        .stop_vm(&valid_id)
        .await
        .map_err(|err| ApiError::from_daemon(&err))?;
    let mcp_auth = Arc::clone(&context.mcp_auth);
    let revoked_vm = valid_id;
    task::spawn_blocking(move || mcp_auth.revoke_vm(&revoked_vm))
        .await
        .map_err(|_| ApiError::internal("VM stop task failed"))?;
    let deleted_scratch = match scratch_dir {
        Some(dir) => {
            let scratch_cleanup = Arc::clone(&context.scratch_cleanup);
            task::spawn_blocking(move || -> Option<ScratchSummary> {
                scratch_cleanup.discard_stopped_vm_dir(&dir)
            })
            .await
            .map_err(|_| ApiError::internal("VM stop task failed"))?
        }
        None => None,
    };
    Ok((StatusCode::OK, Json(StopVmResponse { deleted_scratch })))
}

async fn verify_project_vm(
    context: &ServerContext,
    vm_id: &str,
    project_root_path: &str,
) -> Result<(), ApiError> {
    let store = Arc::clone(&context.store);
    let lookup_id = vm_id.to_owned();
    let expected_root = project_root_path.to_owned();
    task::spawn_blocking(move || -> Result<(), ApiError> {
        let project_roots = load_project_roots(&store).map_err(ApiError::from_store)?;
        let vm = vms::find_running_vm(&lookup_id, &project_roots)
            .ok_or_else(|| ApiError::not_found("vm_not_found", "VM is not running."))?;
        if vm.scratch.is_some() {
            return Err(ApiError::forbidden(
                "vm_project_mismatch",
                "VM does not belong to this project.",
            ));
        }
        let Some(vm_path) = vm.project_path else {
            return Err(ApiError::forbidden(
                "vm_project_mismatch",
                "VM project path is unavailable.",
            ));
        };
        let canonical_vm = std::fs::canonicalize(&vm_path).map_err(|_| {
            ApiError::forbidden("vm_project_mismatch", "VM does not belong to this project.")
        })?;
        let canonical_project = std::fs::canonicalize(&expected_root).map_err(|_| {
            ApiError::forbidden("vm_project_mismatch", "Project path is unavailable.")
        })?;
        if canonical_vm != canonical_project {
            return Err(ApiError::forbidden(
                "vm_project_mismatch",
                "VM does not belong to this project.",
            ));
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
    let store = Arc::clone(&context.store);
    let lookup_id = vm_id.clone();
    let vm = task::spawn_blocking(move || -> Result<_, ApiError> {
        let project_roots = load_project_roots(&store).map_err(ApiError::from_store)?;
        Ok(vms::find_running_vm(&lookup_id, &project_roots))
    })
    .await
    .map_err(|_| ApiError::internal("VM lookup task failed"))??
    .ok_or_else(|| ApiError::not_found("vm_not_found", "VM is not running."))?;
    let scratch = vm.scratch.ok_or_else(|| {
        ApiError::bad_request("not_scratch_vm", "VM does not belong to a scratch session.")
    })?;
    let label = short_vm_label(&vm_id);
    let spec = LaunchSpec::AttachVm {
        owner: TabOwner::Scratch(ScratchSession {
            name: scratch.name,
            dir: PathBuf::from(scratch.path),
        }),
        vm_id,
        label,
    };
    open_terminal_tab(context, spec, size).await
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
        TabOwner::Project(_) => None,
    });
    tab_scratch_dir.or_else(|| {
        vms::find_running_vm(vm_id, project_roots)
            .and_then(|vm| vm.scratch)
            .map(|summary| PathBuf::from(summary.path))
    })
}

fn clamp_terminal_size(cols: u16, rows: u16) -> Result<TerminalSize, ApiError> {
    TerminalSize::new(cols.clamp(2, 500), rows.clamp(2, 200))
        .or_else(|| TerminalSize::new(DEFAULT_COLS, DEFAULT_ROWS))
        .ok_or_else(|| ApiError::bad_request("invalid_size", "Invalid terminal dimensions."))
}

fn normalize_entrypoint(raw: Option<&str>) -> Result<(Option<String>, String), ApiError> {
    match raw.map(str::trim) {
        None | Some("" | "shell") => Ok((None, String::from("shell"))),
        Some("agy") => Ok((Some(String::from("agy")), String::from("agy"))),
        Some("cc") => Ok((Some(String::from("cc")), String::from("cc"))),
        Some("10x") => Ok((Some(String::from("10x")), String::from("10x"))),
        Some("pi") => Ok((Some(String::from("pi")), String::from("pi"))),
        Some(other) => Err(ApiError::bad_request(
            "unknown_entrypoint",
            format!("Unsupported entrypoint: {other}."),
        )),
    }
}

fn validate_vm_id(raw: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    let valid = !trimmed.is_empty()
        && trimmed.len() <= 64
        && trimmed
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
    if !valid {
        return Err(ApiError::bad_request(
            "invalid_vm_id",
            "VM identifier must contain only letters, digits, dashes, or underscores.",
        ));
    }
    Ok(trimmed.to_owned())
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

fn project_to_record(project: Project) -> ProjectRecord {
    ProjectRecord {
        id: project.id.into_inner(),
        name: project.name,
        root_path: project.root_path,
        created_at: project.created_at,
        updated_at: project.updated_at,
    }
}

fn tab_to_summary(tab: TabMeta) -> TabSummary {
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
        TabOwner::Project(project_id) => TabOwnerWire::Project {
            project_id: project_id.into_inner(),
        },
        TabOwner::Scratch(session) => scratch::summarize_scratch_session(&session)
            .map_or(TabOwnerWire::Unknown, TabOwnerWire::Scratch),
    };
    TabSummary {
        id: tab.id.into_inner(),
        owner,
        kind,
        label: tab.label,
        entrypoint: tab.entrypoint,
        vm_id: tab.vm_id,
        title: tab.title,
        state,
        created_at: tab.created_at,
    }
}
