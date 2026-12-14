// SPDX-License-Identifier: AGPL-3.0-only

use std::fmt;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use beamshift_confined_fs::{
    ConfinedOpenError, ConfinedPathError, ConfinedRoot, OpenRegularFileError,
    open_confined_regular_file, open_regular_file,
};
use beamshift_core::board::{BoardStore, TaskId};
use beamshift_core::board_draft::{
    BoardDraftRejection, DraftKind, MAX_DRAFT_FILE_PATH_CHARS, NewBoardDraft,
};
use beamshift_core::mcp_auth::{McpPermission, McpPrincipal, McpSubject};
use beamshift_core::project::{Project, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::terminal::TabKind;
use beamshift_store::{StoreError, TaskWriteRefusal};
use serde_json::Value;
use tokio::task;
use tokio::time::timeout;

use crate::draft_storage::{
    self, AsyncDraftWriter, DraftCopyError, DraftFileGuard, DraftStreamWriteError,
    MAX_DRAFT_FILE_BYTES, ManagedDraftName, extract_allowed_extension,
    stream_reader_to_managed_draft,
};
use crate::files_api::{resolve_tab_cwd, resolve_vm_project_path};
use crate::http_ranges::FileRequestConditions;
use crate::routes::ServerContext;
use crate::vm_files::{VmFileFailure, VmFileFetchOutcome, VmFileReadOptions};

use super::types::{AttachDraftArgs, CallToolResult, DraftOutput};
use super::{ToolCallError, encode_json_result, parse_args, require_permission, run_store};

const VM_DRAFT_CHUNK_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) enum DraftFileError {
    UnsupportedExtension,
    InvalidPath,
    RelativePathNeedsWorkdir,
    LocalRootUnavailable,
    NotFound,
    Symlink,
    OutsideProject,
    NotRegular,
    TooLarge,
    ReadIo(io::Error),
    WriteIo(io::Error),
    WorkdirLookup(&'static str),
}

impl fmt::Display for DraftFileError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedExtension => write!(
                formatter,
                "Unsupported draft file extension. Supported extensions: {}.",
                draft_storage::format_allowed_extensions()
            ),
            Self::InvalidPath => formatter.write_str("Draft file path is invalid."),
            Self::RelativePathNeedsWorkdir => formatter.write_str(
                "Cannot resolve a relative draft file path without an active working directory; pass an absolute path instead.",
            ),
            Self::LocalRootUnavailable => formatter.write_str(
                "Project checkout directory is not available on the host for local draft attachment.",
            ),
            Self::NotFound => formatter.write_str("Draft file not found."),
            Self::Symlink => formatter.write_str("Draft file cannot be a symbolic link."),
            Self::OutsideProject => {
                formatter.write_str("Draft file must be inside the project directory.")
            }
            Self::NotRegular => {
                formatter.write_str("Draft file path must point to a regular file.")
            }
            Self::TooLarge => write!(
                formatter,
                "Draft file exceeds the {} size limit.",
                draft_storage::max_draft_size_label()
            ),
            Self::ReadIo(_) => formatter.write_str("Failed to read draft file."),
            Self::WriteIo(_) => formatter.write_str("Failed to store draft file."),
            Self::WorkdirLookup(msg) => formatter.write_str(msg),
        }
    }
}

pub(super) async fn handle_attach_draft(
    context: &ServerContext,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    require_permission(principal, McpPermission::BoardDraftsWrite)?;
    let args: AttachDraftArgs = parse_args(arguments)?;
    let kind = args
        .kind
        .parse::<DraftKind>()
        .map_err(ToolCallError::InvalidDraftKind)?;

    let raw_path = args.file_path.trim();
    let parsed_path = parse_draft_source_path(raw_path)?;
    let task_id = TaskId::new(args.task_id);

    let project = verify_task_and_load_project(context, principal, task_id).await?;
    let source = resolve_draft_source(context, principal, &project).await?;
    let managed_name = ManagedDraftName::generate(&parsed_path.extension)
        .map_err(|err| ToolCallError::DraftFile(DraftFileError::WriteIo(err)))?;
    let display_path = build_display_path(
        raw_path,
        parsed_path.normalized_relative.as_deref(),
        source.display_base(),
        managed_name.as_str(),
    );
    let new_draft = NewBoardDraft::new(kind, &args.title, &display_path, &principal.author_label)
        .and_then(|draft| draft.with_stored_file(managed_name.as_str()))
        .map_err(ToolCallError::Draft)?;

    let mut draft_guard = match source {
        DraftSource::Vm {
            vm_token,
            vm_workdir,
        } => {
            copy_draft_from_vm(
                context,
                principal,
                &vm_token,
                vm_workdir.as_deref(),
                &parsed_path,
                managed_name,
            )
            .await?
        }
        DraftSource::Local { root } => {
            copy_draft_from_local_project(context, &project.id, root, &parsed_path, managed_name)
                .await?
        }
        DraftSource::ManagerWorkspace { workspace_dir } => {
            copy_draft_from_manager_workspace(
                context,
                &project.id,
                workspace_dir,
                &parsed_path,
                managed_name,
            )
            .await?
        }
    };

    let guard = principal.draft_write_guard();
    let store = Arc::clone(&context.store);
    let created =
        run_store(move || store.create_board_draft_guarded(task_id, &new_draft, &guard)).await?;
    draft_guard.disarm();

    encode_json_result(&DraftOutput::from(&created))
}

struct ParsedSourcePath {
    raw: String,
    extension: String,
    normalized_relative: Option<PathBuf>,
}

enum DraftSource {
    Vm {
        vm_token: String,
        vm_workdir: Option<PathBuf>,
    },
    Local {
        root: ConfinedRoot,
    },
    ManagerWorkspace {
        workspace_dir: PathBuf,
    },
}

impl DraftSource {
    fn display_base(&self) -> Option<&Path> {
        match self {
            Self::Vm { vm_workdir, .. } => vm_workdir.as_deref(),
            Self::Local { root } => Some(root.as_path()),
            Self::ManagerWorkspace { workspace_dir } => Some(workspace_dir.as_path()),
        }
    }
}

fn parse_draft_source_path(raw: &str) -> Result<ParsedSourcePath, ToolCallError> {
    if raw.is_empty() {
        return Err(ToolCallError::Draft(BoardDraftRejection::FilePathBlank));
    }
    if raw.contains('\0') {
        return Err(ToolCallError::Draft(BoardDraftRejection::FilePathHasNul));
    }
    if raw.chars().any(char::is_control) {
        return Err(ToolCallError::DraftFile(DraftFileError::InvalidPath));
    }
    let Some(extension) = extract_allowed_extension(raw) else {
        return Err(ToolCallError::DraftFile(
            DraftFileError::UnsupportedExtension,
        ));
    };

    let normalized_relative = if Path::new(raw).is_absolute() {
        None
    } else {
        if raw.contains('\\') {
            return Err(ToolCallError::Draft(
                BoardDraftRejection::FilePathHasBackslash,
            ));
        }
        let normalized = normalize_safe_relative(raw)?;
        Some(normalized)
    };

    Ok(ParsedSourcePath {
        raw: raw.to_owned(),
        extension,
        normalized_relative,
    })
}

fn normalize_safe_relative(raw: &str) -> Result<PathBuf, ToolCallError> {
    let mut normalized = PathBuf::new();
    for component in Path::new(raw).components() {
        match component {
            Component::Normal(segment) => normalized.push(segment),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(ToolCallError::Draft(
                    BoardDraftRejection::FilePathHasUnsafeSegment,
                ));
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        return Err(ToolCallError::Draft(BoardDraftRejection::FilePathBlank));
    }
    Ok(normalized)
}

async fn verify_task_and_load_project(
    context: &ServerContext,
    principal: &McpPrincipal,
    task_id: TaskId,
) -> Result<Project, ToolCallError> {
    let store = Arc::clone(&context.store);
    let project_id = principal.project_id.clone();
    let (task, project) = run_store(move || {
        let task = store
            .get_task(task_id)?
            .filter(|candidate| candidate.project_id == project_id)
            .ok_or(StoreError::TaskNotFound {
                id: task_id.as_i64(),
            })?;
        let project =
            store
                .get_project(&project_id)?
                .ok_or_else(|| StoreError::ProjectNotFound {
                    id: project_id.as_str().to_owned(),
                })?;
        Ok((task, project))
    })
    .await?;

    if !principal.allows_track(task.track) {
        return Err(ToolCallError::Store(
            TaskWriteRefusal::TrackNotAllowed {
                id: task_id.as_i64(),
                track: task.track,
            }
            .into(),
        ));
    }
    if !principal.allows_draft_task_status(task.status) {
        return Err(ToolCallError::Store(
            TaskWriteRefusal::StatusNotAllowed {
                id: task_id.as_i64(),
                status: task.status,
            }
            .into(),
        ));
    }
    Ok(project)
}

async fn resolve_draft_source(
    context: &ServerContext,
    principal: &McpPrincipal,
    project: &Project,
) -> Result<DraftSource, ToolCallError> {
    match &principal.sub {
        McpSubject::Vm(vm_id) => {
            let vm_token = context
                .clipboard
                .token_for_vm(vm_id)
                .filter(|token| context.vm_files.has_connected_vm(token))
                .ok_or(ToolCallError::VmFile(VmFileFailure::Unavailable))?;
            let vm_workdir = resolve_vm_session_workdir(context, project, vm_id).await?;
            Ok(DraftSource::Vm {
                vm_token,
                vm_workdir,
            })
        }
        McpSubject::Tab(tab_id) => {
            let tab = context
                .daemon
                .get_tab(tab_id)
                .await
                .map_err(ToolCallError::DaemonLookup)?
                .ok_or(ToolCallError::SessionTabNotFound)?;
            match tab.kind {
                TabKind::Vm => {
                    let vm_token = context
                        .clipboard
                        .token_for_tab(tab_id)
                        .filter(|token| context.vm_files.has_connected_vm(token))
                        .ok_or(ToolCallError::VmFile(VmFileFailure::Unavailable))?;
                    let vm_workdir = resolve_tab_cwd(context, &tab)
                        .await
                        .map_err(|(_, msg)| {
                            ToolCallError::DraftFile(DraftFileError::WorkdirLookup(msg))
                        })?
                        .map(PathBuf::from);
                    Ok(DraftSource::Vm {
                        vm_token,
                        vm_workdir,
                    })
                }
                TabKind::Local => {
                    if project.source_kind != ProjectSourceKind::Local {
                        return Err(ToolCallError::DraftFile(
                            DraftFileError::LocalRootUnavailable,
                        ));
                    }
                    let root_path = PathBuf::from(&project.root_path);
                    let root = task::spawn_blocking(move || ConfinedRoot::open(&root_path))
                        .await
                        .map_err(ToolCallError::StorageJoin)?
                        .map_err(|_| {
                            ToolCallError::DraftFile(DraftFileError::LocalRootUnavailable)
                        })?;
                    Ok(DraftSource::Local { root })
                }
            }
        }
        McpSubject::ManagerConversation(conv_id) => {
            let workspace_dir = context.manager_vms.workspace_dir(*conv_id);
            Ok(DraftSource::ManagerWorkspace { workspace_dir })
        }
    }
}

async fn resolve_vm_session_workdir(
    context: &ServerContext,
    project: &Project,
    vm_id: &str,
) -> Result<Option<PathBuf>, ToolCallError> {
    if let Some(tab_id) = context.mcp_auth.active_tab_for_vm(vm_id)
        && let Some(tab) = context
            .daemon
            .get_tab(&tab_id)
            .await
            .map_err(ToolCallError::DaemonLookup)?
        && let Some(cwd) = resolve_tab_cwd(context, &tab)
            .await
            .map_err(|(_, msg)| ToolCallError::DraftFile(DraftFileError::WorkdirLookup(msg)))?
    {
        return Ok(Some(PathBuf::from(cwd)));
    }

    if let Some(path) = resolve_vm_project_path(context, vm_id.to_owned())
        .await
        .map_err(|(_, msg)| ToolCallError::DraftFile(DraftFileError::WorkdirLookup(msg)))?
        .filter(|value| !value.trim().is_empty())
    {
        return Ok(Some(PathBuf::from(path)));
    }

    if project.source_kind == ProjectSourceKind::Local {
        return Ok(Some(PathBuf::from(&project.root_path)));
    }
    Ok(None)
}

async fn copy_draft_from_vm(
    context: &ServerContext,
    principal: &McpPrincipal,
    vm_token: &str,
    vm_workdir: Option<&Path>,
    source: &ParsedSourcePath,
    managed_name: ManagedDraftName,
) -> Result<DraftFileGuard, ToolCallError> {
    let resolved_vm_path = match source.normalized_relative.as_deref() {
        None => source.raw.clone(),
        Some(rel) => {
            let base = vm_workdir.ok_or(ToolCallError::DraftFile(
                DraftFileError::RelativePathNeedsWorkdir,
            ))?;
            let joined = base.join(rel);
            joined
                .to_str()
                .ok_or(ToolCallError::DraftFile(DraftFileError::InvalidPath))?
                .to_owned()
        }
    };

    let outcome = context
        .vm_files
        .fetch_from_vm(
            vm_token,
            &resolved_vm_path,
            VmFileReadOptions {
                preview_max_bytes: Some(MAX_DRAFT_FILE_BYTES),
                conditions: FileRequestConditions::Get {
                    if_none_match: None,
                    range: None,
                },
            },
        )
        .await
        .map_err(ToolCallError::VmFile)?;

    let mut head = match outcome {
        VmFileFetchOutcome::Full(head) => head,
        VmFileFetchOutcome::Partial { .. }
        | VmFileFetchOutcome::Head { .. }
        | VmFileFetchOutcome::NotModified { .. }
        | VmFileFetchOutcome::RangeNotSatisfiable { .. } => {
            return Err(ToolCallError::VmFile(VmFileFailure::Internal));
        }
    };
    if head.size > MAX_DRAFT_FILE_BYTES {
        return Err(ToolCallError::VmFile(VmFileFailure::TooLarge));
    }

    let mut writer = AsyncDraftWriter::create(
        context.data_dir.clone(),
        principal.project_id.clone(),
        managed_name,
    )
    .await
    .map_err(|err| ToolCallError::DraftFile(DraftFileError::WriteIo(err)))?;

    loop {
        let next_chunk = timeout(VM_DRAFT_CHUNK_TIMEOUT, head.chunks.recv())
            .await
            .map_err(|_| ToolCallError::VmFile(VmFileFailure::Timeout))?;
        let Some(chunk_res) = next_chunk else {
            break;
        };
        let chunk = chunk_res.map_err(|_| ToolCallError::VmFile(VmFileFailure::Internal))?;
        writer.write_chunk(&chunk).await.map_err(|err| match err {
            DraftStreamWriteError::TooLarge => ToolCallError::VmFile(VmFileFailure::TooLarge),
            DraftStreamWriteError::Io(io_err) => {
                ToolCallError::DraftFile(DraftFileError::WriteIo(io_err))
            }
        })?;
    }
    if writer.bytes_written() != head.size {
        return Err(ToolCallError::VmFile(VmFileFailure::Internal));
    }

    writer
        .finish()
        .await
        .map_err(|err| ToolCallError::DraftFile(DraftFileError::WriteIo(err)))
}

async fn copy_draft_from_local_project(
    context: &ServerContext,
    project_id: &ProjectId,
    root: ConfinedRoot,
    source: &ParsedSourcePath,
    managed_name: ManagedDraftName,
) -> Result<DraftFileGuard, ToolCallError> {
    let data_dir = context.data_dir.clone();
    let project_id = project_id.clone();
    let raw = source.raw.clone();
    let normalized_rel = source.normalized_relative.clone();

    task::spawn_blocking(move || {
        let candidate = match normalized_rel.as_deref() {
            Some(rel) => rel,
            None => Path::new(&raw),
        };
        let canonical_target = root
            .resolve_regular_file_nofollow(candidate)
            .map_err(|err| match err {
                ConfinedPathError::NotFound => ToolCallError::DraftFile(DraftFileError::NotFound),
                ConfinedPathError::Symlink => ToolCallError::DraftFile(DraftFileError::Symlink),
                ConfinedPathError::OutsideRoot => {
                    ToolCallError::DraftFile(DraftFileError::OutsideProject)
                }
                ConfinedPathError::NotRegular | ConfinedPathError::NotDirectory => {
                    ToolCallError::DraftFile(DraftFileError::NotRegular)
                }
                ConfinedPathError::PermissionDenied(io_err) | ConfinedPathError::Io(io_err) => {
                    ToolCallError::DraftFile(DraftFileError::ReadIo(io_err))
                }
            })?;

        let (mut file, meta) =
            open_regular_file(&canonical_target, true).map_err(|err| match err {
                OpenRegularFileError::NotFound => {
                    ToolCallError::DraftFile(DraftFileError::NotFound)
                }
                OpenRegularFileError::NotRegular => {
                    ToolCallError::DraftFile(DraftFileError::NotRegular)
                }
                OpenRegularFileError::PermissionDenied(io_err)
                | OpenRegularFileError::Io(io_err) => {
                    ToolCallError::DraftFile(DraftFileError::ReadIo(io_err))
                }
            })?;
        if meta.len() > MAX_DRAFT_FILE_BYTES {
            return Err(ToolCallError::DraftFile(DraftFileError::TooLarge));
        }

        stream_reader_to_managed_draft(&data_dir, &project_id, &managed_name, &mut file).map_err(
            |err| match err {
                DraftCopyError::TooLarge => ToolCallError::DraftFile(DraftFileError::TooLarge),
                DraftCopyError::Read(io_err) => {
                    ToolCallError::DraftFile(DraftFileError::ReadIo(io_err))
                }
                DraftCopyError::Write(io_err) => {
                    ToolCallError::DraftFile(DraftFileError::WriteIo(io_err))
                }
            },
        )
    })
    .await
    .map_err(ToolCallError::StorageJoin)?
}

async fn copy_draft_from_manager_workspace(
    context: &ServerContext,
    project_id: &ProjectId,
    workspace_dir: PathBuf,
    source: &ParsedSourcePath,
    managed_name: ManagedDraftName,
) -> Result<DraftFileGuard, ToolCallError> {
    let data_dir = context.data_dir.clone();
    let project_id = project_id.clone();
    let raw = source.raw.clone();
    let normalized_rel = source.normalized_relative.clone();

    task::spawn_blocking(move || {
        let relative = match normalized_rel {
            Some(rel) => rel,
            None => resolve_confined_absolute_relative(&workspace_dir, Path::new(&raw))?,
        };
        let mut file =
            open_confined_regular_file(&workspace_dir, &relative).map_err(|err| match err {
                ConfinedOpenError::InvalidPath => {
                    ToolCallError::DraftFile(DraftFileError::OutsideProject)
                }
                ConfinedOpenError::NotFound => ToolCallError::DraftFile(DraftFileError::NotFound),
                ConfinedOpenError::Symlink => ToolCallError::DraftFile(DraftFileError::Symlink),
                ConfinedOpenError::NotRegular => {
                    ToolCallError::DraftFile(DraftFileError::NotRegular)
                }
                ConfinedOpenError::Io(io_err) => {
                    ToolCallError::DraftFile(DraftFileError::ReadIo(io_err))
                }
            })?;
        let meta = file
            .metadata()
            .map_err(|io_err| ToolCallError::DraftFile(DraftFileError::ReadIo(io_err)))?;
        if meta.len() > MAX_DRAFT_FILE_BYTES {
            return Err(ToolCallError::DraftFile(DraftFileError::TooLarge));
        }

        stream_reader_to_managed_draft(&data_dir, &project_id, &managed_name, &mut file).map_err(
            |err| match err {
                DraftCopyError::TooLarge => ToolCallError::DraftFile(DraftFileError::TooLarge),
                DraftCopyError::Read(io_err) => {
                    ToolCallError::DraftFile(DraftFileError::ReadIo(io_err))
                }
                DraftCopyError::Write(io_err) => {
                    ToolCallError::DraftFile(DraftFileError::WriteIo(io_err))
                }
            },
        )
    })
    .await
    .map_err(ToolCallError::StorageJoin)?
}

fn resolve_confined_absolute_relative(
    workspace_dir: &Path,
    candidate: &Path,
) -> Result<PathBuf, ToolCallError> {
    if let Ok(stripped) = candidate.strip_prefix(workspace_dir) {
        return Ok(stripped.to_path_buf());
    }
    let root = ConfinedRoot::open(workspace_dir).map_err(|err| match err {
        ConfinedPathError::NotFound | ConfinedPathError::NotDirectory => {
            ToolCallError::DraftFile(DraftFileError::LocalRootUnavailable)
        }
        ConfinedPathError::PermissionDenied(io_err) | ConfinedPathError::Io(io_err) => {
            ToolCallError::DraftFile(DraftFileError::ReadIo(io_err))
        }
        ConfinedPathError::NotRegular
        | ConfinedPathError::OutsideRoot
        | ConfinedPathError::Symlink => ToolCallError::DraftFile(DraftFileError::OutsideProject),
    })?;
    candidate
        .strip_prefix(root.as_path())
        .map(Path::to_path_buf)
        .map_err(|_| ToolCallError::DraftFile(DraftFileError::OutsideProject))
}

fn build_display_path(
    raw_path: &str,
    normalized_relative: Option<&Path>,
    base_root: Option<&Path>,
    stored_name: &str,
) -> String {
    if let Some(rel) = normalized_relative
        && let Some(rendered) = render_clean_relative(rel)
    {
        return rendered;
    }

    let source_path = Path::new(raw_path);
    if let Some(base) = base_root
        && let Ok(stripped) = source_path.strip_prefix(base)
        && let Some(rendered) = render_clean_relative(stripped)
    {
        return rendered;
    }

    if let Some(file_name) = source_path.file_name().and_then(|name| name.to_str())
        && let Some(rendered) = render_clean_relative(Path::new(file_name))
    {
        return rendered;
    }

    stored_name.to_owned()
}

fn render_clean_relative(rel: &Path) -> Option<String> {
    let mut segments = Vec::new();
    for component in rel.components() {
        match component {
            Component::Normal(seg) => {
                let text = seg.to_str()?;
                if text.is_empty() || text.contains(['/', '\\', '\0']) {
                    return None;
                }
                segments.push(text);
            }
            _ => return None,
        }
    }
    if segments.is_empty() {
        return None;
    }
    let joined = segments.join("/");
    (joined.chars().count() <= MAX_DRAFT_FILE_PATH_CHARS).then_some(joined)
}
