// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use beamshift_confined_fs::{
    ConfinedOpenError, ConfinedPathError, ConfinedRoot, open_confined_regular_file,
};
use beamshift_core::board::{BoardStore, TaskId};
use beamshift_core::board_draft::{
    BoardDraftRejection, DraftKind, DraftSlug, MAX_DRAFT_FILE_PATH_CHARS, NewBoardDraft,
};
use beamshift_core::mcp_auth::{McpPermission, McpPrincipal, McpSubject};
use beamshift_core::project::ProjectId;
use beamshift_store::{SqliteStore, StoreError, TaskWriteRefusal};
use serde_json::Value;
use tokio::task;

use crate::draft_storage::{
    self, DraftCopyError, DraftFileGuard, MAX_DRAFT_FILE_BYTES, ManagedDraftName,
    extract_allowed_extension, stream_reader_to_managed_draft,
};
use crate::manager_vm::workspace_dir_for;

use super::types::{AttachDraftArgs, CallToolResult, DraftOutput};
use super::{ToolCallError, encode_json_result, parse_args, require_permission, run_store};

#[derive(Debug)]
pub(super) enum DraftFileError {
    UnsupportedExtension,
    InvalidPath,
    WorkspaceUnavailable,
    NotFound,
    Symlink,
    OutsideWorkspace,
    NotRegular,
    TooLarge,
    ReadIo(io::Error),
    WriteIo(io::Error),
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
            Self::WorkspaceUnavailable => {
                formatter.write_str("Project Manager workspace directory is not available.")
            }
            Self::NotFound => formatter.write_str("Draft file not found."),
            Self::Symlink => formatter.write_str("Draft file cannot be a symbolic link."),
            Self::OutsideWorkspace => {
                formatter.write_str("Draft file must be inside the workspace directory.")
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
        }
    }
}

impl Error for DraftFileError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ReadIo(err) | Self::WriteIo(err) => Some(err),
            Self::UnsupportedExtension
            | Self::InvalidPath
            | Self::WorkspaceUnavailable
            | Self::NotFound
            | Self::Symlink
            | Self::OutsideWorkspace
            | Self::NotRegular
            | Self::TooLarge => None,
        }
    }
}

pub(super) async fn handle_attach_draft(
    store: &Arc<SqliteStore>,
    data_dir: &Path,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    require_permission(principal, McpPermission::BoardDraftsWrite)?;
    let McpSubject::ManagerConversation(conv_id) = &principal.sub else {
        return Err(ToolCallError::DraftRequiresManagerSession);
    };
    let args: AttachDraftArgs = parse_args(arguments)?;
    let kind = args
        .kind
        .parse::<DraftKind>()
        .map_err(ToolCallError::InvalidDraftKind)?;
    let slug = args
        .slug
        .as_deref()
        .map(DraftSlug::parse)
        .transpose()
        .map_err(ToolCallError::Draft)?;

    let raw_path = args.file_path.trim();
    let parsed_path = parse_draft_source_path(raw_path)?;
    let task_id = TaskId::new(args.task_id);

    verify_task_allows_draft(store, principal, task_id).await?;
    let workspace_dir = workspace_dir_for(data_dir, *conv_id);
    let managed_name = ManagedDraftName::generate(&parsed_path.extension)
        .map_err(|err| ToolCallError::DraftFile(DraftFileError::WriteIo(err)))?;
    let display_path = build_display_path(
        raw_path,
        parsed_path.normalized_relative.as_deref(),
        &workspace_dir,
        managed_name.as_str(),
    );
    let mut new_draft =
        NewBoardDraft::new(kind, &args.title, &display_path, &principal.author_label)
            .and_then(|draft| draft.with_stored_file(managed_name.as_str()))
            .map(|draft| draft.with_touched_conversation(*conv_id))
            .map_err(ToolCallError::Draft)?;
    if let Some(slug) = slug {
        new_draft = new_draft.with_slug(slug);
    }

    let mut draft_guard = copy_draft_from_manager_workspace(
        data_dir,
        &principal.project_id,
        workspace_dir,
        &parsed_path,
        managed_name,
    )
    .await?;

    let guard = principal.draft_write_guard();
    let store = Arc::clone(store);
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
    if raw.ends_with('/') {
        return Err(ToolCallError::Draft(
            BoardDraftRejection::FilePathHasUnsafeSegment,
        ));
    }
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

async fn verify_task_allows_draft(
    store: &Arc<SqliteStore>,
    principal: &McpPrincipal,
    task_id: TaskId,
) -> Result<(), ToolCallError> {
    let store = Arc::clone(store);
    let project_id = principal.project_id.clone();
    let subject = principal.sub.clone();
    let (task, revocation) = run_store(move || {
        let task = store
            .get_task(task_id)?
            .filter(|candidate| candidate.project_id == project_id)
            .ok_or(StoreError::TaskNotFound {
                id: task_id.as_i64(),
            })?;
        let mut rev = store.active_claim_revocation_for_task(&project_id, &subject, task_id)?;
        if rev.is_none()
            && let Some(parent_id) = task.parent_task_id
        {
            rev = store.active_claim_revocation_for_task(&project_id, &subject, parent_id)?;
        }
        Ok((task, rev))
    })
    .await?;

    if let Some(rev) = revocation {
        return Err(ToolCallError::ClaimRevoked(Box::new(rev)));
    }

    if !principal.allows_track(task.track) {
        return Err(ToolCallError::Store(
            TaskWriteRefusal::TrackNotAllowed {
                id: task_id.as_i64(),
                track: task.track,
            }
            .into(),
        ));
    }
    let blocked_status = (!principal.allows_draft_task_status(task.status))
        .then_some(task.status)
        .or_else(|| {
            task.stored_status
                .filter(|&stored| !principal.allows_draft_task_status(stored))
        });
    if let Some(status) = blocked_status {
        return Err(ToolCallError::Store(
            TaskWriteRefusal::StatusNotAllowed {
                id: task_id.as_i64(),
                status,
            }
            .into(),
        ));
    }
    Ok(())
}

async fn copy_draft_from_manager_workspace(
    data_dir: &Path,
    project_id: &ProjectId,
    workspace_dir: PathBuf,
    source: &ParsedSourcePath,
    managed_name: ManagedDraftName,
) -> Result<DraftFileGuard, ToolCallError> {
    let data_dir = data_dir.to_path_buf();
    let project_id = project_id.clone();
    let raw = source.raw.clone();
    let normalized_rel = source.normalized_relative.clone();

    task::spawn_blocking(move || {
        let root = open_workspace_root(&workspace_dir)?;
        let relative = match normalized_rel {
            Some(rel) => rel,
            None => root
                .relative_path_of_absolute(Path::new(&raw))
                .ok_or(ToolCallError::DraftFile(DraftFileError::OutsideWorkspace))?,
        };
        let (mut file, meta) = open_confined_regular_file(&workspace_dir, &relative)
            .map_err(map_confined_open_error)?;
        copy_opened_draft_file(&data_dir, &project_id, &managed_name, &mut file, &meta)
    })
    .await
    .map_err(ToolCallError::StorageJoin)?
}

fn open_workspace_root(workspace_dir: &Path) -> Result<ConfinedRoot, ToolCallError> {
    ConfinedRoot::open(workspace_dir).map_err(|err| match err {
        ConfinedPathError::NotFound | ConfinedPathError::NotDirectory(_) => {
            ToolCallError::DraftFile(DraftFileError::WorkspaceUnavailable)
        }
        ConfinedPathError::PermissionDenied(io_err) | ConfinedPathError::Io(io_err) => {
            ToolCallError::DraftFile(DraftFileError::ReadIo(io_err))
        }
        ConfinedPathError::NotRegular
        | ConfinedPathError::OutsideRoot
        | ConfinedPathError::Symlink => ToolCallError::DraftFile(DraftFileError::OutsideWorkspace),
    })
}

fn map_confined_open_error(err: ConfinedOpenError) -> ToolCallError {
    match err {
        ConfinedOpenError::InvalidPath => {
            ToolCallError::DraftFile(DraftFileError::OutsideWorkspace)
        }
        ConfinedOpenError::NotFound => ToolCallError::DraftFile(DraftFileError::NotFound),
        ConfinedOpenError::Symlink => ToolCallError::DraftFile(DraftFileError::Symlink),
        ConfinedOpenError::NotRegular => ToolCallError::DraftFile(DraftFileError::NotRegular),
        ConfinedOpenError::Io(io_err) => ToolCallError::DraftFile(DraftFileError::ReadIo(io_err)),
    }
}

fn copy_opened_draft_file(
    data_dir: &Path,
    project_id: &ProjectId,
    managed_name: &ManagedDraftName,
    file: &mut std::fs::File,
    meta: &std::fs::Metadata,
) -> Result<DraftFileGuard, ToolCallError> {
    if meta.len() > MAX_DRAFT_FILE_BYTES {
        return Err(ToolCallError::DraftFile(DraftFileError::TooLarge));
    }
    stream_reader_to_managed_draft(data_dir, project_id, managed_name, file).map_err(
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
}

fn build_display_path(
    raw_path: &str,
    normalized_relative: Option<&Path>,
    base_root: &Path,
    stored_name: &str,
) -> String {
    if let Some(rel) = normalized_relative
        && let Some(rendered) = render_clean_relative(rel)
    {
        return rendered;
    }

    let source_path = Path::new(raw_path);
    if let Ok(stripped) = source_path.strip_prefix(base_root)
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
