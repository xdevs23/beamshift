// SPDX-License-Identifier: AGPL-3.0-only

use std::fs::{self, File, Metadata, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use axum::http::StatusCode;
use beamshift_confined_fs::{ConfinedOpenError, ConfinedPathError, ConfinedRoot};
use beamshift_core::board_draft::validate_stored_file_name;
use beamshift_core::project::ProjectId;
use tokio::io::AsyncWriteExt;
use tokio::task;
use tracing::warn;
use uuid::Uuid;

use crate::files_api::is_inline_asset;
use crate::private_files::{PreviousAccess, create_private_dir};

pub const MAX_DRAFT_FILE_BYTES: u64 = 16 * 1024 * 1024;
pub const ALLOWED_DRAFT_EXTENSIONS: &[&str] = &[
    "html", "htm", "md", "txt", "svg", "png", "jpg", "jpeg", "webp", "pdf",
];

const DRAFTS_DIR_NAME: &str = "drafts";
const OWNER_ONLY_FILE_MODE: u32 = 0o600;
const DRAFT_COPY_BUFFER_BYTES: usize = 64 * 1024;
const BYTES_PER_MIB: u64 = 1024 * 1024;

pub struct ManagedDraftName(String);

impl ManagedDraftName {
    pub fn generate(ext: &str) -> io::Result<Self> {
        if !is_allowed_draft_extension(ext) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unsupported draft file extension",
            ));
        }
        let stored_name = format!("{}.{ext}", Uuid::new_v4());
        let validated = validate_stored_file_name(&stored_name).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "generated draft file name is invalid",
            )
        })?;
        Ok(Self(validated.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

pub struct DraftFileGuard {
    path: PathBuf,
    armed: bool,
}

impl DraftFileGuard {
    pub const fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for DraftFileGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Err(err) = fs::remove_file(&self.path)
            && err.kind() != io::ErrorKind::NotFound
        {
            warn!(
                path = %self.path.display(),
                %err,
                "failed to remove orphaned managed draft file"
            );
        }
    }
}

struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    const fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    const fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Err(err) = fs::remove_file(&self.path)
            && err.kind() != io::ErrorKind::NotFound
        {
            warn!(
                path = %self.path.display(),
                %err,
                "failed to remove temporary managed draft file"
            );
        }
    }
}

pub enum DraftCopyError {
    TooLarge,
    Read(io::Error),
    Write(io::Error),
}

pub enum DraftStreamWriteError {
    TooLarge,
    Io(io::Error),
}

pub struct AsyncDraftWriter {
    file: tokio::fs::File,
    temp: TempFileGuard,
    final_path: PathBuf,
    written: u64,
}

impl AsyncDraftWriter {
    pub async fn create(
        data_dir: PathBuf,
        project_id: ProjectId,
        name: ManagedDraftName,
    ) -> io::Result<Self> {
        let prepared =
            task::spawn_blocking(move || prepare_draft_temp(&data_dir, &project_id, &name))
                .await
                .map_err(|err| io::Error::other(format!("draft staging task failed: {err}")))??;
        Ok(Self {
            file: tokio::fs::File::from_std(prepared.file),
            temp: prepared.temp,
            final_path: prepared.final_path,
            written: 0,
        })
    }

    pub async fn write_chunk(&mut self, chunk: &[u8]) -> Result<(), DraftStreamWriteError> {
        let chunk_len = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
        let next_total = self.written.saturating_add(chunk_len);
        if next_total > MAX_DRAFT_FILE_BYTES {
            return Err(DraftStreamWriteError::TooLarge);
        }
        self.file
            .write_all(chunk)
            .await
            .map_err(DraftStreamWriteError::Io)?;
        self.written = next_total;
        Ok(())
    }

    pub const fn bytes_written(&self) -> u64 {
        self.written
    }

    pub async fn finish(self) -> io::Result<DraftFileGuard> {
        let Self {
            file,
            mut temp,
            final_path,
            ..
        } = self;
        let std_file = file.into_std().await;
        task::spawn_blocking(move || {
            std_file.sync_all()?;
            drop(std_file);
            fs::rename(&temp.path, &final_path)?;
            temp.disarm();
            Ok(DraftFileGuard {
                path: final_path,
                armed: true,
            })
        })
        .await
        .map_err(|err| io::Error::other(format!("draft finalize task failed: {err}")))?
    }
}

pub fn extract_allowed_extension(path: &str) -> Option<String> {
    let ext = Path::new(path)
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase)?;
    is_allowed_draft_extension(&ext).then_some(ext)
}

pub fn is_allowed_draft_extension(ext: &str) -> bool {
    ALLOWED_DRAFT_EXTENSIONS.contains(&ext)
}

pub fn format_allowed_extensions() -> String {
    ALLOWED_DRAFT_EXTENSIONS
        .iter()
        .map(|ext| format!(".{ext}"))
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn max_draft_size_label() -> String {
    if MAX_DRAFT_FILE_BYTES.is_multiple_of(BYTES_PER_MIB) {
        format!("{} MiB", MAX_DRAFT_FILE_BYTES / BYTES_PER_MIB)
    } else {
        format!("{MAX_DRAFT_FILE_BYTES} bytes")
    }
}

pub fn is_draft_inline_asset(path: &Path) -> bool {
    if is_inline_asset(path) {
        return true;
    }
    let ext = path
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase);
    matches!(ext.as_deref(), Some("md" | "txt"))
}

pub fn open_managed_draft_file(
    data_dir: &Path,
    project_id: &ProjectId,
    stored_file: &str,
) -> Result<(File, Metadata, PathBuf), (StatusCode, &'static str)> {
    let safe_name = validate_stored_file_name(stored_file)
        .map_err(|_| (StatusCode::FORBIDDEN, "Invalid draft file name."))?;
    let project_dir = project_drafts_dir(data_dir, project_id)
        .ok_or((StatusCode::FORBIDDEN, "Invalid draft project directory."))?;
    let root = ConfinedRoot::open(&project_dir)
        .map_err(|_| (StatusCode::NOT_FOUND, "Draft file not found."))?;
    let (file, metadata) = root
        .open_regular_file_within(Path::new(safe_name))
        .map_err(|err| match err {
            ConfinedOpenError::Symlink => (
                StatusCode::FORBIDDEN,
                "Draft file cannot be a symbolic link.",
            ),
            ConfinedOpenError::InvalidPath => (
                StatusCode::FORBIDDEN,
                "Draft file is outside the managed drafts directory.",
            ),
            ConfinedOpenError::NotRegular => {
                (StatusCode::BAD_REQUEST, "Path is not a regular file.")
            }
            ConfinedOpenError::NotFound => (StatusCode::NOT_FOUND, "Draft file not found."),
            ConfinedOpenError::Io(io_err) if io_err.kind() == io::ErrorKind::PermissionDenied => {
                warn!(%io_err, stored_file = safe_name, "managed draft file access denied");
                (StatusCode::FORBIDDEN, "File cannot be read.")
            }
            ConfinedOpenError::Io(io_err) => {
                warn!(%io_err, stored_file = safe_name, "failed to open managed draft file");
                (StatusCode::INTERNAL_SERVER_ERROR, "Failed to read file.")
            }
        })?;
    Ok((file, metadata, PathBuf::from(safe_name)))
}

pub fn stream_reader_to_managed_draft(
    data_dir: &Path,
    project_id: &ProjectId,
    name: &ManagedDraftName,
    reader: &mut impl Read,
) -> Result<DraftFileGuard, DraftCopyError> {
    let mut staged =
        prepare_draft_temp(data_dir, project_id, name).map_err(DraftCopyError::Write)?;
    let mut buf = vec![0_u8; DRAFT_COPY_BUFFER_BYTES];
    let mut written: u64 = 0;
    loop {
        let read = match reader.read(&mut buf) {
            Ok(count) => count,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(DraftCopyError::Read(err)),
        };
        if read == 0 {
            break;
        }
        let chunk_len = u64::try_from(read).unwrap_or(u64::MAX);
        let next_total = written.saturating_add(chunk_len);
        if next_total > MAX_DRAFT_FILE_BYTES {
            return Err(DraftCopyError::TooLarge);
        }
        staged
            .file
            .write_all(&buf[..read])
            .map_err(DraftCopyError::Write)?;
        written = next_total;
    }
    staged.file.sync_all().map_err(DraftCopyError::Write)?;
    drop(staged.file);
    fs::rename(&staged.temp.path, &staged.final_path).map_err(DraftCopyError::Write)?;
    staged.temp.disarm();
    Ok(DraftFileGuard {
        path: staged.final_path,
        armed: true,
    })
}

pub fn remove_managed_draft_file(data_dir: &Path, project_id: &ProjectId, stored_file: &str) {
    let Ok(safe_name) = validate_stored_file_name(stored_file) else {
        warn!(
            stored_file,
            "refusing to delete invalid managed draft filename"
        );
        return;
    };
    let Some(project_dir) = project_drafts_dir(data_dir, project_id) else {
        warn!(
            project_id = project_id.as_str(),
            "refusing to delete draft for invalid project id"
        );
        return;
    };
    let root = match ConfinedRoot::open(&project_dir) {
        Ok(root) => root,
        Err(ConfinedPathError::NotFound) => return,
        Err(err) => {
            warn!(path = %project_dir.display(), %err, "failed to resolve managed drafts directory");
            return;
        }
    };
    let target = root.as_path().join(safe_name);
    if let Err(err) = fs::remove_file(&target)
        && err.kind() != io::ErrorKind::NotFound
    {
        warn!(path = %target.display(), %err, "failed to remove managed draft file");
    }
}

pub fn remove_project_drafts_dir(data_dir: &Path, project_id: &ProjectId) {
    let Ok(safe_project) = validate_stored_file_name(project_id.as_str()) else {
        warn!(
            project_id = project_id.as_str(),
            "refusing to delete drafts directory for invalid project id"
        );
        return;
    };
    let drafts_root = data_dir.join(DRAFTS_DIR_NAME);
    let root = match ConfinedRoot::open(&drafts_root) {
        Ok(root) => root,
        Err(ConfinedPathError::NotFound) => return,
        Err(err) => {
            warn!(path = %drafts_root.display(), %err, "failed to resolve managed drafts root directory");
            return;
        }
    };
    let candidate = root.as_path().join(safe_project);
    match root.resolve_dir_nofollow(Path::new(safe_project)) {
        Ok(resolved) if resolved == candidate => {
            if let Err(err) = fs::remove_dir_all(&resolved)
                && err.kind() != io::ErrorKind::NotFound
            {
                warn!(path = %resolved.display(), %err, "failed to remove project drafts directory");
            }
        }
        Ok(resolved) => {
            warn!(
                path = %resolved.display(),
                root = %root.as_path().display(),
                "refusing to remove project drafts directory outside managed drafts root"
            );
        }
        Err(ConfinedPathError::NotFound) => {}
        Err(ConfinedPathError::Symlink | ConfinedPathError::NotDirectory(_)) => {
            warn!(
                path = %candidate.display(),
                "refusing to remove project drafts path that is not a real directory"
            );
        }
        Err(ConfinedPathError::OutsideRoot) => {
            warn!(
                path = %candidate.display(),
                root = %root.as_path().display(),
                "refusing to remove project drafts directory outside managed drafts root"
            );
        }
        Err(err) => {
            warn!(path = %candidate.display(), %err, "failed to resolve project drafts directory");
        }
    }
}

struct PreparedDraftTemp {
    file: File,
    temp: TempFileGuard,
    final_path: PathBuf,
}

fn prepare_draft_temp(
    data_dir: &Path,
    project_id: &ProjectId,
    name: &ManagedDraftName,
) -> io::Result<PreparedDraftTemp> {
    let drafts_root = data_dir.join(DRAFTS_DIR_NAME);
    warn_if_shared(&drafts_root, &create_private_dir(&drafts_root)?);
    let project_dir = project_drafts_dir(data_dir, project_id).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "invalid project id for drafts")
    })?;
    warn_if_shared(&project_dir, &create_private_dir(&project_dir)?);

    let final_path = project_dir.join(name.as_str());
    let temp_path = project_dir.join(format!(".{}.{}.tmp", name.as_str(), Uuid::new_v4()));
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(OWNER_ONLY_FILE_MODE)
        .open(&temp_path)?;
    let temp = TempFileGuard::new(temp_path);
    file.set_permissions(Permissions::from_mode(OWNER_ONLY_FILE_MODE))?;
    Ok(PreparedDraftTemp {
        file,
        temp,
        final_path,
    })
}

fn project_drafts_dir(data_dir: &Path, project_id: &ProjectId) -> Option<PathBuf> {
    let safe_project = validate_stored_file_name(project_id.as_str()).ok()?;
    Some(data_dir.join(DRAFTS_DIR_NAME).join(safe_project))
}

fn warn_if_shared(path: &Path, previous_access: &PreviousAccess) {
    if let PreviousAccess::Shared { mode } = previous_access {
        warn!(
            path = %path.display(),
            previous_mode = format_args!("{mode:o}"),
            "other accounts had access to this drafts directory, which is now restricted to its owner"
        );
    }
}
