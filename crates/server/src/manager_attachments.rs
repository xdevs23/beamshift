// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::error::Error;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::{Path as AxumPath, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use beamshift_confined_fs::{ConfinedPathError, ConfinedRoot};
use beamshift_contracts::{ApiErrorResponse, ManagerAttachmentUploadResponse};
use beamshift_core::project::{ProjectId, ProjectStore};
use tokio::task;
use tracing::{error, warn};
use uuid::Uuid;

use crate::attachment_name::{AttachmentFileName, AttachmentNameHeaderError};
use crate::local_attachments::{
    LocalAttachmentError, PRIVATE_FILE_MODE, ensure_private_dir_async, remove_tree_logged,
    stream_body_to_private_file,
};
use crate::private_files::{PreviousAccess, create_private_dir};
use crate::routes::ServerContext;

const PENDING_UPLOADS_SUBDIR: &str = "manager/pending-uploads";
const WORKSPACE_ATTACHMENTS_DIR: &str = "attachments";

pub struct ManagerAttachmentStore {
    root: ConfinedRoot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedManagerAttachment {
    pub id: String,
    pub name: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct ValidatedAttachment {
    pub file_name: String,
    pub source_path: PathBuf,
    pub upload_dir: PathBuf,
}

pub struct MaterializedBatch {
    moved: Vec<MovedAttachment>,
}

struct MovedAttachment {
    source_path: PathBuf,
    dest_path: PathBuf,
    final_name: String,
    upload_dir: PathBuf,
}

impl MaterializedBatch {
    #[must_use]
    pub fn names(&self) -> Vec<String> {
        self.moved
            .iter()
            .map(|entry| entry.final_name.clone())
            .collect()
    }

    pub fn commit(self) {
        let parent_dirs: HashSet<PathBuf> = self
            .moved
            .iter()
            .filter_map(|entry| entry.upload_dir.parent().map(Path::to_path_buf))
            .collect();
        for entry in self.moved {
            remove_tree_sync_logged(&entry.upload_dir);
        }
        for project_dir in parent_dirs {
            remove_empty_dir_if_possible(&project_dir);
        }
    }

    pub fn rollback(self) {
        for entry in self.moved.into_iter().rev() {
            if let Err(err) = move_file_replacing(&entry.dest_path, &entry.source_path) {
                warn!(
                    source = %entry.dest_path.display(),
                    target = %entry.source_path.display(),
                    %err,
                    "failed to roll back materialized manager attachment"
                );
            }
        }
    }
}

#[derive(Debug)]
pub enum ManagerAttachmentStoreError {
    InvalidProjectId,
    Confined(ConfinedPathError),
    Storage(LocalAttachmentError),
}

impl fmt::Display for ManagerAttachmentStoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidProjectId => formatter.write_str("invalid project identifier"),
            Self::Confined(err) => write!(formatter, "confined attachment path error: {err}"),
            Self::Storage(err) => err.fmt(formatter),
        }
    }
}

impl Error for ManagerAttachmentStoreError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidProjectId => None,
            Self::Confined(err) => Some(err),
            Self::Storage(err) => Some(err),
        }
    }
}

#[derive(Debug)]
pub enum ManagerAttachmentDeleteError {
    InvalidProjectId,
    InvalidAttachmentId,
    Confined(ConfinedPathError),
}

impl fmt::Display for ManagerAttachmentDeleteError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidProjectId => formatter.write_str("invalid project identifier"),
            Self::InvalidAttachmentId => formatter.write_str("invalid attachment identifier"),
            Self::Confined(err) => write!(formatter, "confined attachment path error: {err}"),
        }
    }
}

impl Error for ManagerAttachmentDeleteError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidProjectId | Self::InvalidAttachmentId => None,
            Self::Confined(err) => Some(err),
        }
    }
}

#[derive(Debug)]
pub enum ManagerAttachmentResolveError {
    InvalidProjectId,
    InvalidAttachmentId {
        id: String,
    },
    DuplicateAttachmentId {
        id: String,
    },
    AttachmentNotFound {
        id: String,
    },
    Io {
        path: PathBuf,
        source: io::Error,
    },
    Confined {
        id: String,
        source: ConfinedPathError,
    },
}

impl fmt::Display for ManagerAttachmentResolveError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidProjectId => formatter.write_str("invalid project identifier"),
            Self::InvalidAttachmentId { id } => {
                write!(formatter, "invalid attachment identifier {id}")
            }
            Self::DuplicateAttachmentId { id } => {
                write!(formatter, "duplicate attachment identifier {id}")
            }
            Self::AttachmentNotFound { id } => write!(formatter, "attachment {id} not found"),
            Self::Io { path, .. } => {
                write!(
                    formatter,
                    "failed to read attachment directory {}",
                    path.display()
                )
            }
            Self::Confined { id, .. } => {
                write!(formatter, "attachment {id} resolved outside staging root")
            }
        }
    }
}

impl Error for ManagerAttachmentResolveError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Confined { source, .. } => Some(source),
            Self::InvalidProjectId
            | Self::InvalidAttachmentId { .. }
            | Self::DuplicateAttachmentId { .. }
            | Self::AttachmentNotFound { .. } => None,
        }
    }
}

#[derive(Debug)]
pub enum ManagerAttachmentMaterializeError {
    CreateDirectory {
        path: PathBuf,
        source: io::Error,
    },
    Confined {
        path: PathBuf,
        source: ConfinedPathError,
    },
    MoveFile {
        source_path: PathBuf,
        dest_path: PathBuf,
        source: io::Error,
    },
}

impl fmt::Display for ManagerAttachmentMaterializeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CreateDirectory { path, .. } => write!(
                formatter,
                "failed to prepare manager attachment directory {}",
                path.display()
            ),
            Self::Confined { path, .. } => write!(
                formatter,
                "manager attachment directory {} failed confinement check",
                path.display()
            ),
            Self::MoveFile {
                source_path,
                dest_path,
                ..
            } => write!(
                formatter,
                "failed to materialize attachment from {} to {}",
                source_path.display(),
                dest_path.display()
            ),
        }
    }
}

impl Error for ManagerAttachmentMaterializeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::CreateDirectory { source, .. } | Self::MoveFile { source, .. } => Some(source),
            Self::Confined { source, .. } => Some(source),
        }
    }
}

impl ManagerAttachmentStore {
    pub fn open_under_data_dir(data_dir: &Path) -> Result<Self, LocalAttachmentError> {
        Self::open(data_dir.join(PENDING_UPLOADS_SUBDIR))
    }

    pub fn open(root: PathBuf) -> Result<Self, LocalAttachmentError> {
        ensure_private_directory_sync(&root).map_err(|source| {
            LocalAttachmentError::CreateDirectory {
                path: root.clone(),
                source,
            }
        })?;
        let confined =
            ConfinedRoot::open(&root).map_err(|err| LocalAttachmentError::ResolveDirectory {
                path: root,
                source: io::Error::other(err.to_string()),
            })?;
        Ok(Self { root: confined })
    }

    pub async fn clear_all(&self) {
        let mut entries = match tokio::fs::read_dir(self.root.as_path()).await {
            Ok(entries) => entries,
            Err(err) => {
                warn!(
                    path = %self.root.as_path().display(),
                    %err,
                    "failed to list pending manager uploads during startup cleanup"
                );
                return;
            }
        };
        loop {
            match entries.next_entry().await {
                Ok(Some(entry)) => {
                    let path = entry.path();
                    match entry.file_type().await {
                        Ok(file_type) if file_type.is_dir() => remove_tree_logged(&path).await,
                        Ok(_) => {
                            if let Err(err) = tokio::fs::remove_file(&path).await
                                && err.kind() != io::ErrorKind::NotFound
                            {
                                warn!(
                                    path = %path.display(),
                                    %err,
                                    "failed to remove stale pending manager upload entry"
                                );
                            }
                        }
                        Err(err) => {
                            warn!(
                                path = %path.display(),
                                %err,
                                "failed to inspect pending manager upload entry"
                            );
                        }
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    warn!(
                        path = %self.root.as_path().display(),
                        %err,
                        "failed to read pending manager uploads directory"
                    );
                    break;
                }
            }
        }
    }

    pub async fn store(
        &self,
        project_id: &ProjectId,
        name: &AttachmentFileName,
        body: Body,
    ) -> Result<StagedManagerAttachment, ManagerAttachmentStoreError> {
        let project_uuid = Uuid::parse_str(project_id.as_str())
            .map_err(|_| ManagerAttachmentStoreError::InvalidProjectId)?;
        let upload_uuid = Uuid::new_v4();
        let rel_dir = PathBuf::from(project_uuid.to_string()).join(upload_uuid.to_string());
        let target_dir = self.root.as_path().join(&rel_dir);
        ensure_private_dir_async(&target_dir)
            .await
            .map_err(ManagerAttachmentStoreError::Storage)?;
        let confined_dir = self
            .root
            .resolve_dir_nofollow(&rel_dir)
            .map_err(ManagerAttachmentStoreError::Confined)?;

        let stored = match stream_body_to_private_file(&confined_dir, name, body).await {
            Ok(stored) => stored,
            Err(err) => {
                remove_tree_logged(&confined_dir).await;
                if let Some(project_dir) = confined_dir.parent() {
                    remove_empty_dir_if_possible(project_dir);
                }
                return Err(ManagerAttachmentStoreError::Storage(err));
            }
        };

        Ok(StagedManagerAttachment {
            id: upload_uuid.to_string(),
            name: name.as_str().to_owned(),
            size_bytes: stored.size_bytes,
        })
    }

    pub async fn delete(
        &self,
        project_id: &ProjectId,
        attachment_id: &str,
    ) -> Result<(), ManagerAttachmentDeleteError> {
        let project_uuid = Uuid::parse_str(project_id.as_str())
            .map_err(|_| ManagerAttachmentDeleteError::InvalidProjectId)?;
        let upload_uuid = Uuid::parse_str(attachment_id)
            .map_err(|_| ManagerAttachmentDeleteError::InvalidAttachmentId)?;
        let rel_dir = PathBuf::from(project_uuid.to_string()).join(upload_uuid.to_string());
        let upload_dir = match self.root.resolve_dir_nofollow(&rel_dir) {
            Ok(dir) => dir,
            Err(ConfinedPathError::NotFound) => return Ok(()),
            Err(err) => return Err(ManagerAttachmentDeleteError::Confined(err)),
        };
        remove_tree_logged(&upload_dir).await;
        if let Some(project_dir) = upload_dir.parent() {
            remove_empty_dir_if_possible(project_dir);
        }
        Ok(())
    }

    pub fn validate_batch(
        &self,
        project_id: &ProjectId,
        attachment_ids: &[String],
    ) -> Result<Vec<ValidatedAttachment>, ManagerAttachmentResolveError> {
        if attachment_ids.is_empty() {
            return Ok(Vec::new());
        }
        let project_uuid = Uuid::parse_str(project_id.as_str())
            .map_err(|_| ManagerAttachmentResolveError::InvalidProjectId)?;
        let project_segment = project_uuid.to_string();
        let mut seen = HashSet::with_capacity(attachment_ids.len());
        let mut validated = Vec::with_capacity(attachment_ids.len());

        for raw_id in attachment_ids {
            let upload_uuid = Uuid::parse_str(raw_id).map_err(|_| {
                ManagerAttachmentResolveError::InvalidAttachmentId { id: raw_id.clone() }
            })?;
            if !seen.insert(upload_uuid) {
                return Err(ManagerAttachmentResolveError::DuplicateAttachmentId {
                    id: raw_id.clone(),
                });
            }
            let rel_dir = PathBuf::from(&project_segment).join(upload_uuid.to_string());
            let upload_dir = match self.root.resolve_dir_nofollow(&rel_dir) {
                Ok(dir) => dir,
                Err(ConfinedPathError::NotFound) => {
                    return Err(ManagerAttachmentResolveError::AttachmentNotFound {
                        id: raw_id.clone(),
                    });
                }
                Err(source) => {
                    return Err(ManagerAttachmentResolveError::Confined {
                        id: raw_id.clone(),
                        source,
                    });
                }
            };
            let file_name = find_staged_file_name(&upload_dir, raw_id)?;
            let rel_file = rel_dir.join(&file_name);
            let source_path = match self.root.resolve_regular_file_nofollow(&rel_file) {
                Ok(path) => path,
                Err(ConfinedPathError::NotFound) => {
                    return Err(ManagerAttachmentResolveError::AttachmentNotFound {
                        id: raw_id.clone(),
                    });
                }
                Err(source) => {
                    return Err(ManagerAttachmentResolveError::Confined {
                        id: raw_id.clone(),
                        source,
                    });
                }
            };
            validated.push(ValidatedAttachment {
                file_name,
                source_path,
                upload_dir,
            });
        }

        Ok(validated)
    }

    pub fn materialize_into_workspace(
        attachments: &[ValidatedAttachment],
        workspace_dir: &Path,
    ) -> Result<MaterializedBatch, ManagerAttachmentMaterializeError> {
        if attachments.is_empty() {
            return Ok(MaterializedBatch { moved: Vec::new() });
        }
        ensure_private_directory_sync(workspace_dir).map_err(|source| {
            ManagerAttachmentMaterializeError::CreateDirectory {
                path: workspace_dir.to_path_buf(),
                source,
            }
        })?;
        let attachments_dir = workspace_dir.join(WORKSPACE_ATTACHMENTS_DIR);
        ensure_private_directory_sync(&attachments_dir).map_err(|source| {
            ManagerAttachmentMaterializeError::CreateDirectory {
                path: attachments_dir.clone(),
                source,
            }
        })?;
        let confined_dest = ConfinedRoot::open_nofollow(&attachments_dir).map_err(|source| {
            ManagerAttachmentMaterializeError::Confined {
                path: attachments_dir.clone(),
                source,
            }
        })?;

        let mut moved = Vec::with_capacity(attachments.len());
        for attachment in attachments {
            match move_file_non_overwriting(
                &attachment.source_path,
                confined_dest.as_path(),
                &attachment.file_name,
            ) {
                Ok((final_name, dest_path)) => {
                    moved.push(MovedAttachment {
                        source_path: attachment.source_path.clone(),
                        dest_path,
                        final_name,
                        upload_dir: attachment.upload_dir.clone(),
                    });
                }
                Err((dest_path, source)) => {
                    MaterializedBatch { moved }.rollback();
                    return Err(ManagerAttachmentMaterializeError::MoveFile {
                        source_path: attachment.source_path.clone(),
                        dest_path,
                        source,
                    });
                }
            }
        }

        Ok(MaterializedBatch { moved })
    }
}

#[must_use]
pub fn plan_batch_names(attachments: &[ValidatedAttachment]) -> Vec<String> {
    let mut used = HashSet::with_capacity(attachments.len());
    let mut planned = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        let mut suffix = 1_u32;
        loop {
            let candidate = disambiguated_name(&attachment.file_name, suffix);
            if used.insert(candidate.clone()) {
                planned.push(candidate);
                break;
            }
            suffix = suffix.saturating_add(1);
        }
    }
    planned
}

#[must_use]
pub fn format_message_with_attachments(attachment_names: &[String], content: &str) -> String {
    let trimmed = content.trim();
    if attachment_names.is_empty() {
        return trimmed.to_owned();
    }
    let listed = attachment_names
        .iter()
        .map(|name| format!("`{WORKSPACE_ATTACHMENTS_DIR}/{name}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let header = format!("Attached files: {listed}");
    if trimmed.is_empty() {
        header
    } else {
        format!("{header}\n\n{trimmed}")
    }
}

pub enum ManagerAttachmentApiError {
    MissingFileName,
    UnreadableFileName,
    InvalidProjectId,
    InvalidAttachmentId,
    ProjectNotFound,
    UploadInterrupted,
    HostWriteFailed,
    Storage,
}

impl ManagerAttachmentApiError {
    const fn status(&self) -> StatusCode {
        match self {
            Self::MissingFileName
            | Self::UnreadableFileName
            | Self::InvalidProjectId
            | Self::InvalidAttachmentId
            | Self::UploadInterrupted => StatusCode::BAD_REQUEST,
            Self::ProjectNotFound => StatusCode::NOT_FOUND,
            Self::HostWriteFailed | Self::Storage => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    const fn code(&self) -> &'static str {
        match self {
            Self::MissingFileName => "missing_file_name",
            Self::UnreadableFileName => "unreadable_file_name",
            Self::InvalidProjectId => "invalid_project_id",
            Self::InvalidAttachmentId => "invalid_attachment_id",
            Self::ProjectNotFound => "project_not_found",
            Self::UploadInterrupted => "upload_interrupted",
            Self::HostWriteFailed => "host_write_failed",
            Self::Storage => "internal_error",
        }
    }

    const fn message(&self) -> &'static str {
        match self {
            Self::MissingFileName => "Missing file name header",
            Self::UnreadableFileName => "Invalid file name",
            Self::InvalidProjectId => "Invalid project identifier",
            Self::InvalidAttachmentId => "Invalid attachment identifier",
            Self::ProjectNotFound => "Project not found.",
            Self::UploadInterrupted => "Upload interrupted before finishing",
            Self::HostWriteFailed => "Server couldn't save the uploaded file",
            Self::Storage => "Failed to access project storage.",
        }
    }
}

impl IntoResponse for ManagerAttachmentApiError {
    fn into_response(self) -> Response {
        (
            self.status(),
            Json(ApiErrorResponse {
                code: self.code().to_owned(),
                message: self.message().to_owned(),
            }),
        )
            .into_response()
    }
}

pub async fn upload_attachment(
    State(context): State<Arc<ServerContext>>,
    AxumPath(project_id): AxumPath<String>,
    request: Request,
) -> Result<Json<ManagerAttachmentUploadResponse>, ManagerAttachmentApiError> {
    let filename =
        AttachmentFileName::sanitized_from_headers(request.headers()).map_err(|err| match err {
            AttachmentNameHeaderError::Missing => ManagerAttachmentApiError::MissingFileName,
            AttachmentNameHeaderError::Unreadable => ManagerAttachmentApiError::UnreadableFileName,
        })?;
    let project_id = ProjectId::new(project_id);
    ensure_project_exists_async(&context, &project_id).await?;

    let staged = context
        .manager_attachments
        .store(&project_id, &filename, request.into_body())
        .await
        .map_err(|err| match err {
            ManagerAttachmentStoreError::InvalidProjectId => {
                ManagerAttachmentApiError::InvalidProjectId
            }
            ManagerAttachmentStoreError::Storage(LocalAttachmentError::ReceiveBody { .. }) => {
                warn!(%err, "manager attachment upload ended early");
                ManagerAttachmentApiError::UploadInterrupted
            }
            other => {
                error!(%other, "server could not save an uploaded manager attachment");
                ManagerAttachmentApiError::HostWriteFailed
            }
        })?;

    Ok(Json(ManagerAttachmentUploadResponse {
        id: staged.id,
        name: staged.name,
        size_bytes: staged.size_bytes,
    }))
}

pub async fn delete_attachment(
    State(context): State<Arc<ServerContext>>,
    AxumPath((project_id, attachment_id)): AxumPath<(String, String)>,
) -> Result<StatusCode, ManagerAttachmentApiError> {
    let project_id = ProjectId::new(project_id);
    context
        .manager_attachments
        .delete(&project_id, &attachment_id)
        .await
        .map_err(|err| match err {
            ManagerAttachmentDeleteError::InvalidProjectId => {
                ManagerAttachmentApiError::InvalidProjectId
            }
            ManagerAttachmentDeleteError::InvalidAttachmentId => {
                ManagerAttachmentApiError::InvalidAttachmentId
            }
            ManagerAttachmentDeleteError::Confined(cause) => {
                error!(%cause, "failed to delete manager attachment due to confinement error");
                ManagerAttachmentApiError::HostWriteFailed
            }
        })?;
    Ok(StatusCode::NO_CONTENT)
}

async fn ensure_project_exists_async(
    context: &ServerContext,
    project_id: &ProjectId,
) -> Result<(), ManagerAttachmentApiError> {
    let store = Arc::clone(&context.store);
    let pid = project_id.clone();
    let project = task::spawn_blocking(move || store.get_project(&pid))
        .await
        .map_err(|err| {
            error!(%err, "manager attachment project lookup task failed");
            ManagerAttachmentApiError::Storage
        })?
        .map_err(|err| {
            error!(%err, "failed to look up project for manager attachment");
            ManagerAttachmentApiError::Storage
        })?;
    if project.is_some() {
        Ok(())
    } else {
        Err(ManagerAttachmentApiError::ProjectNotFound)
    }
}

fn find_staged_file_name(
    upload_dir: &Path,
    raw_id: &str,
) -> Result<String, ManagerAttachmentResolveError> {
    let entries = fs::read_dir(upload_dir).map_err(|source| ManagerAttachmentResolveError::Io {
        path: upload_dir.to_path_buf(),
        source,
    })?;
    let mut found: Option<String> = None;
    for entry in entries {
        let entry = entry.map_err(|source| ManagerAttachmentResolveError::Io {
            path: upload_dir.to_path_buf(),
            source,
        })?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if name.starts_with('.')
            && Path::new(&name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("part"))
        {
            continue;
        }
        if found.replace(name).is_some() {
            return Err(ManagerAttachmentResolveError::AttachmentNotFound {
                id: raw_id.to_owned(),
            });
        }
    }
    found.ok_or_else(|| ManagerAttachmentResolveError::AttachmentNotFound {
        id: raw_id.to_owned(),
    })
}

fn disambiguated_name(original: &str, suffix: u32) -> String {
    if suffix <= 1 {
        return original.to_owned();
    }
    match split_stem_and_extension(original) {
        Some((stem, ext)) => format!("{stem}-{suffix}{ext}"),
        None => format!("{original}-{suffix}"),
    }
}

fn split_stem_and_extension(name: &str) -> Option<(&str, &str)> {
    let dot = name.rfind('.')?;
    if dot == 0 || dot + 1 >= name.len() {
        return None;
    }
    Some((&name[..dot], &name[dot..]))
}

fn move_file_non_overwriting(
    source_path: &Path,
    dest_dir: &Path,
    original_name: &str,
) -> Result<(String, PathBuf), (PathBuf, io::Error)> {
    let mut suffix = 1_u32;
    loop {
        let candidate_name = disambiguated_name(original_name, suffix);
        let candidate_path = dest_dir.join(&candidate_name);
        match fs::hard_link(source_path, &candidate_path) {
            Ok(()) => {
                if let Err(err) = fs::remove_file(source_path) {
                    if let Err(cleanup_err) = fs::remove_file(&candidate_path)
                        && cleanup_err.kind() != io::ErrorKind::NotFound
                    {
                        warn!(
                            path = %candidate_path.display(),
                            %cleanup_err,
                            "failed to remove linked attachment after unlink failure"
                        );
                    }
                    return Err((candidate_path, err));
                }
                return Ok((candidate_name, candidate_path));
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                suffix = suffix.saturating_add(1);
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::CrossesDevices | io::ErrorKind::Unsupported
                ) =>
            {
                match copy_new_private_file_and_remove(source_path, &candidate_path) {
                    Ok(()) => return Ok((candidate_name, candidate_path)),
                    Err(copy_err) if copy_err.kind() == io::ErrorKind::AlreadyExists => {
                        suffix = suffix.saturating_add(1);
                    }
                    Err(copy_err) => return Err((candidate_path, copy_err)),
                }
            }
            Err(err) => return Err((candidate_path, err)),
        }
    }
}

fn ensure_private_directory_sync(path: &Path) -> io::Result<()> {
    if let PreviousAccess::Shared { mode } = create_private_dir(path)? {
        warn!(
            path = %path.display(),
            previous_mode = format_args!("{mode:04o}"),
            "tightened manager attachment directory permissions to owner-only"
        );
    }
    Ok(())
}

fn copy_new_private_file_and_remove(source_path: &Path, dest_path: &Path) -> io::Result<()> {
    let mut input = File::open(source_path)?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(PRIVATE_FILE_MODE)
        .open(dest_path)?;
    if let Err(err) = io::copy(&mut input, &mut output).and_then(|_| output.flush()) {
        drop(output);
        if let Err(cleanup_err) = fs::remove_file(dest_path)
            && cleanup_err.kind() != io::ErrorKind::NotFound
        {
            warn!(
                path = %dest_path.display(),
                %cleanup_err,
                "failed to remove partially copied manager attachment"
            );
        }
        return Err(err);
    }
    drop(output);
    drop(input);
    fs::remove_file(source_path)
}

fn move_file_replacing(source_path: &Path, dest_path: &Path) -> io::Result<()> {
    match fs::rename(source_path, dest_path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::CrossesDevices => {
            let mut input = File::open(source_path)?;
            let mut output = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(PRIVATE_FILE_MODE)
                .open(dest_path)?;
            io::copy(&mut input, &mut output).and_then(|_| output.flush())?;
            drop(output);
            drop(input);
            fs::remove_file(source_path)
        }
        Err(err) => Err(err),
    }
}

fn remove_tree_sync_logged(path: &Path) {
    if let Err(err) = fs::remove_dir_all(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        warn!(
            path = %path.display(),
            %err,
            "failed to remove staged manager attachment directory"
        );
    }
}

fn remove_empty_dir_if_possible(path: &Path) {
    if let Err(err) = fs::remove_dir(path)
        && !matches!(
            err.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
        )
    {
        warn!(
            path = %path.display(),
            %err,
            "failed to remove empty manager attachment project directory"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use axum::body::Body;
    use beamshift_core::project::ProjectId;
    use uuid::Uuid;

    use crate::attachment_name::AttachmentFileName;

    use super::{
        ManagerAttachmentDeleteError, ManagerAttachmentResolveError, ManagerAttachmentStore,
        ManagerAttachmentStoreError, format_message_with_attachments, plan_batch_names,
    };

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir().join(format!(
                "beamshift-manager-attachments-{label}-{}",
                Uuid::new_v4()
            ));
            fs::create_dir_all(&path)?;
            Ok(Self { path })
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.path)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!("cleanup failed for {}: {err}", self.path.display());
            }
        }
    }

    #[tokio::test]
    async fn store_validate_materialize_and_disambiguate_collisions() -> Result<(), String> {
        let root = TempDirGuard::new("roundtrip").map_err(|err| err.to_string())?;
        let pending_root = root.path.join("pending");
        let workspace_dir = root.path.join("workspace");
        let store = ManagerAttachmentStore::open(pending_root).map_err(|err| err.to_string())?;
        let project_id = ProjectId::new(Uuid::new_v4().to_string());

        let name_a = AttachmentFileName::sanitized_from_client_name("design spec (final).png");
        assert_eq!(name_a.as_str(), "design_spec_final_.png");

        let first = store
            .store(&project_id, &name_a, Body::from("first-image-bytes"))
            .await
            .map_err(|err| err.to_string())?;
        assert_eq!(first.name, "design_spec_final_.png");
        assert_eq!(first.size_bytes, 17);

        let second = store
            .store(&project_id, &name_a, Body::from("second-image-bytes"))
            .await
            .map_err(|err| err.to_string())?;

        let validated = store
            .validate_batch(&project_id, &[first.id.clone(), second.id.clone()])
            .map_err(|err| err.to_string())?;
        assert_eq!(validated.len(), 2);
        assert_eq!(
            plan_batch_names(&validated),
            vec![
                String::from("design_spec_final_.png"),
                String::from("design_spec_final_-2.png"),
            ]
        );

        let staged_mode = fs::metadata(&validated[0].source_path)
            .map_err(|err| err.to_string())?
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(staged_mode, 0o600);

        let batch = ManagerAttachmentStore::materialize_into_workspace(&validated, &workspace_dir)
            .map_err(|err| err.to_string())?;
        let names = batch.names();
        assert_eq!(
            names,
            vec![
                String::from("design_spec_final_.png"),
                String::from("design_spec_final_-2.png"),
            ]
        );
        batch.commit();

        let disk_first = fs::read_to_string(
            workspace_dir
                .join("attachments")
                .join("design_spec_final_.png"),
        )
        .map_err(|err| err.to_string())?;
        let disk_second = fs::read_to_string(
            workspace_dir
                .join("attachments")
                .join("design_spec_final_-2.png"),
        )
        .map_err(|err| err.to_string())?;
        assert_eq!(disk_first, "first-image-bytes");
        assert_eq!(disk_second, "second-image-bytes");

        let third = store
            .store(&project_id, &name_a, Body::from("third-image-bytes"))
            .await
            .map_err(|err| err.to_string())?;
        let validated_third = store
            .validate_batch(&project_id, &[third.id])
            .map_err(|err| err.to_string())?;
        let batch_third =
            ManagerAttachmentStore::materialize_into_workspace(&validated_third, &workspace_dir)
                .map_err(|err| err.to_string())?;
        assert_eq!(
            batch_third.names(),
            vec![String::from("design_spec_final_-3.png")]
        );
        batch_third.commit();
        Ok(())
    }

    #[tokio::test]
    async fn rejects_traversal_invalid_uuids_and_duplicates() -> Result<(), String> {
        let root = TempDirGuard::new("validation").map_err(|err| err.to_string())?;
        let store = ManagerAttachmentStore::open(root.path.join("pending"))
            .map_err(|err| err.to_string())?;
        let good_project = ProjectId::new(Uuid::new_v4().to_string());
        let bad_project = ProjectId::new("../escape");
        let name = AttachmentFileName::sanitized_from_client_name("notes.txt");

        let bad_store = store.store(&bad_project, &name, Body::from("x")).await;
        assert!(matches!(
            bad_store,
            Err(ManagerAttachmentStoreError::InvalidProjectId)
        ));

        let bad_delete = store.delete(&good_project, "../escape").await;
        assert!(matches!(
            bad_delete,
            Err(ManagerAttachmentDeleteError::InvalidAttachmentId)
        ));

        let bad_delete_project = store
            .delete(&bad_project, &Uuid::new_v4().to_string())
            .await;
        assert!(matches!(
            bad_delete_project,
            Err(ManagerAttachmentDeleteError::InvalidProjectId)
        ));

        let staged = store
            .store(&good_project, &name, Body::from("hello"))
            .await
            .map_err(|err| err.to_string())?;

        let dup = store.validate_batch(&good_project, &[staged.id.clone(), staged.id.clone()]);
        assert!(matches!(
            dup,
            Err(ManagerAttachmentResolveError::DuplicateAttachmentId { .. })
        ));

        let missing = store.validate_batch(&good_project, &[Uuid::new_v4().to_string()]);
        assert!(matches!(
            missing,
            Err(ManagerAttachmentResolveError::AttachmentNotFound { .. })
        ));

        let other_project = ProjectId::new(Uuid::new_v4().to_string());
        let cross_project = store.validate_batch(&other_project, &[staged.id]);
        assert!(matches!(
            cross_project,
            Err(ManagerAttachmentResolveError::AttachmentNotFound { .. })
        ));
        Ok(())
    }

    #[tokio::test]
    async fn delete_is_idempotent_and_clear_all_removes_stale_uploads() -> Result<(), String> {
        let root = TempDirGuard::new("cleanup").map_err(|err| err.to_string())?;
        let store = ManagerAttachmentStore::open(root.path.join("pending"))
            .map_err(|err| err.to_string())?;
        let project_id = ProjectId::new(Uuid::new_v4().to_string());
        let name = AttachmentFileName::sanitized_from_client_name("report.pdf");

        let staged = store
            .store(&project_id, &name, Body::from("pdf"))
            .await
            .map_err(|err| err.to_string())?;
        store
            .delete(&project_id, &staged.id)
            .await
            .map_err(|err| err.to_string())?;
        store
            .delete(&project_id, &staged.id)
            .await
            .map_err(|err| err.to_string())?;
        assert!(matches!(
            store.validate_batch(&project_id, &[staged.id]),
            Err(ManagerAttachmentResolveError::AttachmentNotFound { .. })
        ));

        let stale = store
            .store(&project_id, &name, Body::from("stale"))
            .await
            .map_err(|err| err.to_string())?;
        store.clear_all().await;
        assert!(matches!(
            store.validate_batch(&project_id, &[stale.id]),
            Err(ManagerAttachmentResolveError::AttachmentNotFound { .. })
        ));
        Ok(())
    }

    #[tokio::test]
    async fn rollback_restores_staged_file_on_failure() -> Result<(), String> {
        let root = TempDirGuard::new("rollback").map_err(|err| err.to_string())?;
        let workspace_dir = root.path.join("workspace");
        let store = ManagerAttachmentStore::open(root.path.join("pending"))
            .map_err(|err| err.to_string())?;
        let project_id = ProjectId::new(Uuid::new_v4().to_string());
        let name = AttachmentFileName::sanitized_from_client_name("diagram.png");
        let staged = store
            .store(&project_id, &name, Body::from("pngdata"))
            .await
            .map_err(|err| err.to_string())?;
        let validated = store
            .validate_batch(&project_id, std::slice::from_ref(&staged.id))
            .map_err(|err| err.to_string())?;
        let batch = ManagerAttachmentStore::materialize_into_workspace(&validated, &workspace_dir)
            .map_err(|err| err.to_string())?;
        batch.rollback();

        assert!(
            !workspace_dir
                .join("attachments")
                .join("diagram.png")
                .exists()
        );
        let revalidated = store.validate_batch(&project_id, &[staged.id]);
        assert!(revalidated.is_ok());
        Ok(())
    }

    #[test]
    fn formats_message_with_and_without_user_text() {
        assert_eq!(
            format_message_with_attachments(&[String::from("shot.png")], ""),
            "Attached files: `attachments/shot.png`"
        );
        assert_eq!(
            format_message_with_attachments(
                &[String::from("a.png"), String::from("b.pdf")],
                "  Inspect these  ",
            ),
            "Attached files: `attachments/a.png`, `attachments/b.pdf`\n\nInspect these"
        );
        assert_eq!(format_message_with_attachments(&[], "  hello "), "hello");
    }
}
