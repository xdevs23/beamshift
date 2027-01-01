// SPDX-License-Identifier: AGPL-3.0-only

mod errors;
mod paths;
#[cfg(test)]
mod tests;

use std::fs::{self, File, Metadata, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use beamshift_confined_fs::{
    ConfinedOpenError, ConfinedPathError, ConfinedRoot, open_confined_regular_file,
};
use beamshift_contracts::{DRAFT_SNIFF_HEADER_BYTES, is_safe_inline_image};
use beamshift_core::board_draft::validate_stored_file_name;
use beamshift_core::board_evidence::TaskEvidenceId;
use beamshift_core::project::ProjectId;
use serde::{Deserialize, Serialize};
use tracing::warn;
use uuid::Uuid;

use crate::draft_storage::MAX_DRAFT_FILE_BYTES;
use crate::private_files::{PreviousAccess, create_private_dir};

pub use errors::{OpenEvidenceContentError, StageEvidenceError};
use paths::{
    ParsedReferencePath, parse_reference_path, sanitize_evidence_filename,
    sniff_evidence_file_media_type, sniff_evidence_media_type,
};

pub const MAX_EVIDENCE_FILE_BYTES: u64 = MAX_DRAFT_FILE_BYTES;

const EVIDENCE_DIR_NAME: &str = "board-evidence";
const PAYLOAD_FILE_NAME: &str = "payload";
const META_FILE_NAME: &str = "meta.json";
const MAX_META_FILE_BYTES: u64 = 16 * 1024;
const OWNER_ONLY_FILE_MODE: u32 = 0o600;
const COPY_BUFFER_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceContentMeta {
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: u64,
    pub is_image: bool,
}

pub struct OpenedEvidenceContent {
    pub file: File,
    pub metadata: Metadata,
    pub content_meta: EvidenceContentMeta,
    pub sniffed_mime_type: &'static str,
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
                "failed to remove temporary managed evidence file"
            );
        }
    }
}

pub struct StagedEvidenceSnapshot {
    project_dir: PathBuf,
    temp_payload: TempFileGuard,
    meta: EvidenceContentMeta,
}

impl StagedEvidenceSnapshot {
    pub fn commit(mut self, evidence_id: TaskEvidenceId) -> io::Result<EvidenceContentMeta> {
        let segment = evidence_id_segment(evidence_id).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid evidence id for commit",
            )
        })?;
        let entry_dir = self.project_dir.join(segment);
        warn_if_shared(&entry_dir, &create_private_dir(&entry_dir)?);

        let meta_bytes = serde_json::to_vec(&self.meta).map_err(io::Error::other)?;
        let meta_temp_path = entry_dir.join(format!(".meta.{}.tmp", Uuid::new_v4()));
        let mut meta_temp = TempFileGuard::new(meta_temp_path.clone());
        let mut meta_file = create_owner_only_file(&meta_temp_path)?;
        meta_file.write_all(&meta_bytes)?;
        meta_file.sync_all()?;
        drop(meta_file);

        let final_payload = entry_dir.join(PAYLOAD_FILE_NAME);
        let final_meta = entry_dir.join(META_FILE_NAME);
        fs::rename(&self.temp_payload.path, &final_payload)?;
        self.temp_payload.disarm();
        if let Err(err) = fs::rename(&meta_temp.path, &final_meta) {
            if let Err(rm_err) = fs::remove_file(&final_payload)
                && rm_err.kind() != io::ErrorKind::NotFound
            {
                warn!(path = %final_payload.display(), %rm_err, "failed to clean up payload after metadata rename error");
            }
            return Err(err);
        }
        meta_temp.disarm();
        Ok(self.meta)
    }
}

pub fn stage_evidence_from_confined_roots(
    data_dir: &Path,
    project_id: &ProjectId,
    reference: &str,
    candidate_roots: &[PathBuf],
) -> Result<StagedEvidenceSnapshot, StageEvidenceError> {
    let parsed = parse_reference_path(reference)?;
    let (mut source_file, source_meta, filename) = open_from_roots(&parsed, candidate_roots)?;
    if source_meta.len() > MAX_EVIDENCE_FILE_BYTES {
        return Err(StageEvidenceError::TooLarge);
    }

    let evidence_root = data_dir.join(EVIDENCE_DIR_NAME);
    warn_if_shared(
        &evidence_root,
        &create_private_dir(&evidence_root).map_err(StageEvidenceError::WriteIo)?,
    );
    let project_dir =
        project_evidence_dir(data_dir, project_id).ok_or(StageEvidenceError::InvalidProjectDir)?;
    warn_if_shared(
        &project_dir,
        &create_private_dir(&project_dir).map_err(StageEvidenceError::WriteIo)?,
    );

    let temp_path = project_dir.join(format!(".staging-{}.tmp", Uuid::new_v4()));
    let temp_guard = TempFileGuard::new(temp_path.clone());
    let mut dest_file = create_owner_only_file(&temp_path).map_err(StageEvidenceError::WriteIo)?;

    let (written, header) = copy_bounded_and_capture_header(&mut source_file, &mut dest_file)?;
    dest_file.sync_all().map_err(StageEvidenceError::WriteIo)?;
    drop(dest_file);

    let mime_type = sniff_evidence_media_type(&filename, &header);
    let meta = EvidenceContentMeta {
        filename,
        mime_type: mime_type.to_owned(),
        size_bytes: written,
        is_image: is_safe_inline_image(mime_type),
    };

    Ok(StagedEvidenceSnapshot {
        project_dir,
        temp_payload: temp_guard,
        meta,
    })
}

pub fn read_evidence_metadata(
    data_dir: &Path,
    project_id: &ProjectId,
    evidence_id: TaskEvidenceId,
) -> Option<EvidenceContentMeta> {
    let entry_root = open_evidence_entry_root(data_dir, project_id, evidence_id).ok()?;
    let (mut meta_file, meta_stat) = entry_root
        .open_regular_file_within(Path::new(META_FILE_NAME))
        .ok()?;
    if meta_stat.len() > MAX_META_FILE_BYTES {
        return None;
    }
    let (_, payload_stat) = entry_root
        .open_regular_file_within(Path::new(PAYLOAD_FILE_NAME))
        .ok()?;
    let mut meta = read_meta_json(&mut meta_file).ok()?;
    meta.size_bytes = payload_stat.len();
    Some(meta)
}

pub fn open_evidence_content(
    data_dir: &Path,
    project_id: &ProjectId,
    evidence_id: TaskEvidenceId,
) -> Result<OpenedEvidenceContent, OpenEvidenceContentError> {
    let entry_root = open_evidence_entry_root(data_dir, project_id, evidence_id)?;
    let (mut meta_file, meta_stat) = entry_root
        .open_regular_file_within(Path::new(META_FILE_NAME))
        .map_err(map_entry_open_error)?;
    if meta_stat.len() > MAX_META_FILE_BYTES {
        return Err(OpenEvidenceContentError::InvalidMetadata);
    }
    let content_meta =
        read_meta_json(&mut meta_file).map_err(|_| OpenEvidenceContentError::InvalidMetadata)?;

    let (mut payload_file, payload_stat) = entry_root
        .open_regular_file_within(Path::new(PAYLOAD_FILE_NAME))
        .map_err(map_entry_open_error)?;
    let sniffed_mime_type =
        sniff_evidence_file_media_type(&mut payload_file, &content_meta.filename)
            .map_err(OpenEvidenceContentError::Io)?;

    Ok(OpenedEvidenceContent {
        file: payload_file,
        metadata: payload_stat,
        content_meta,
        sniffed_mime_type,
    })
}

pub fn remove_project_evidence_dir(data_dir: &Path, project_id: &ProjectId) {
    let Ok(safe_project) = validate_stored_file_name(project_id.as_str()) else {
        warn!(
            project_id = project_id.as_str(),
            "refusing to delete evidence directory for invalid project id"
        );
        return;
    };
    let evidence_root = data_dir.join(EVIDENCE_DIR_NAME);
    let root = match ConfinedRoot::open(&evidence_root) {
        Ok(root) => root,
        Err(ConfinedPathError::NotFound) => return,
        Err(err) => {
            warn!(path = %evidence_root.display(), %err, "failed to resolve managed evidence root directory");
            return;
        }
    };
    let candidate = root.as_path().join(safe_project);
    match root.resolve_dir_nofollow(Path::new(safe_project)) {
        Ok(resolved) if resolved == candidate => {
            if let Err(err) = fs::remove_dir_all(&resolved)
                && err.kind() != io::ErrorKind::NotFound
            {
                warn!(path = %resolved.display(), %err, "failed to remove project evidence directory");
            }
        }
        Ok(resolved) => {
            warn!(
                path = %resolved.display(),
                root = %root.as_path().display(),
                "refusing to remove project evidence directory outside managed evidence root"
            );
        }
        Err(ConfinedPathError::NotFound) => {}
        Err(err) => {
            warn!(path = %candidate.display(), %err, "refusing to remove unsafe project evidence path");
        }
    }
}

fn open_from_roots(
    parsed: &ParsedReferencePath,
    candidate_roots: &[PathBuf],
) -> Result<(File, Metadata, String), StageEvidenceError> {
    match parsed {
        ParsedReferencePath::Relative(rel) => {
            let filename = sanitize_evidence_filename(rel);
            for root in candidate_roots {
                match open_confined_regular_file(root, rel) {
                    Ok((file, meta)) => return Ok((file, meta, filename)),
                    Err(ConfinedOpenError::NotFound) => {}
                    Err(ConfinedOpenError::Symlink) => return Err(StageEvidenceError::Symlink),
                    Err(ConfinedOpenError::InvalidPath) => {
                        return Err(StageEvidenceError::InvalidPath);
                    }
                    Err(ConfinedOpenError::NotRegular) => {
                        return Err(StageEvidenceError::NotRegular);
                    }
                    Err(ConfinedOpenError::Io(err)) => {
                        return Err(StageEvidenceError::ReadIo(err));
                    }
                }
            }
            Err(StageEvidenceError::NotFound)
        }
        ParsedReferencePath::Absolute(abs) => {
            let filename = sanitize_evidence_filename(abs);
            let mut matched_root = false;
            for root in candidate_roots {
                let Ok(confined) = ConfinedRoot::open(root) else {
                    continue;
                };
                let Some(rel) = confined.relative_path_of_absolute(abs) else {
                    continue;
                };
                matched_root = true;
                match open_confined_regular_file(confined.as_path(), &rel) {
                    Ok((file, meta)) => return Ok((file, meta, filename)),
                    Err(ConfinedOpenError::NotFound) => {}
                    Err(ConfinedOpenError::Symlink) => return Err(StageEvidenceError::Symlink),
                    Err(ConfinedOpenError::InvalidPath) => {
                        return Err(StageEvidenceError::InvalidPath);
                    }
                    Err(ConfinedOpenError::NotRegular) => {
                        return Err(StageEvidenceError::NotRegular);
                    }
                    Err(ConfinedOpenError::Io(err)) => {
                        return Err(StageEvidenceError::ReadIo(err));
                    }
                }
            }
            if matched_root {
                Err(StageEvidenceError::NotFound)
            } else {
                Err(StageEvidenceError::OutsideRoot)
            }
        }
    }
}

fn copy_bounded_and_capture_header(
    reader: &mut impl Read,
    writer: &mut impl Write,
) -> Result<(u64, Vec<u8>), StageEvidenceError> {
    let mut buf = vec![0_u8; COPY_BUFFER_BYTES];
    let mut header = Vec::with_capacity(DRAFT_SNIFF_HEADER_BYTES);
    let mut written: u64 = 0;
    loop {
        let count = match reader.read(&mut buf) {
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(StageEvidenceError::ReadIo(err)),
        };
        if count == 0 {
            break;
        }
        let chunk_len = u64::try_from(count).unwrap_or(u64::MAX);
        let next_total = written.saturating_add(chunk_len);
        if next_total > MAX_EVIDENCE_FILE_BYTES {
            return Err(StageEvidenceError::TooLarge);
        }
        if header.len() < DRAFT_SNIFF_HEADER_BYTES {
            let take = (DRAFT_SNIFF_HEADER_BYTES - header.len()).min(count);
            header.extend_from_slice(&buf[..take]);
        }
        writer
            .write_all(&buf[..count])
            .map_err(StageEvidenceError::WriteIo)?;
        written = next_total;
    }
    Ok((written, header))
}

fn open_evidence_entry_root(
    data_dir: &Path,
    project_id: &ProjectId,
    evidence_id: TaskEvidenceId,
) -> Result<ConfinedRoot, OpenEvidenceContentError> {
    let safe_project = validate_stored_file_name(project_id.as_str())
        .map_err(|_| OpenEvidenceContentError::InvalidProjectDir)?;
    let segment =
        evidence_id_segment(evidence_id).ok_or(OpenEvidenceContentError::InvalidEvidenceId)?;
    let evidence_root = data_dir.join(EVIDENCE_DIR_NAME);
    let base = ConfinedRoot::open(&evidence_root).map_err(map_dir_error)?;
    let project_path = base
        .resolve_dir_nofollow(Path::new(safe_project))
        .map_err(map_dir_error)?;
    let project_root = ConfinedRoot::open(&project_path).map_err(map_dir_error)?;
    let entry_path = project_root
        .resolve_dir_nofollow(Path::new(&segment))
        .map_err(map_dir_error)?;
    ConfinedRoot::open(&entry_path).map_err(map_dir_error)
}

fn map_dir_error(err: ConfinedPathError) -> OpenEvidenceContentError {
    match err {
        ConfinedPathError::NotFound => OpenEvidenceContentError::NotFound,
        ConfinedPathError::Symlink => OpenEvidenceContentError::Symlink,
        ConfinedPathError::OutsideRoot => OpenEvidenceContentError::OutsideRoot,
        ConfinedPathError::NotRegular | ConfinedPathError::NotDirectory(_) => {
            OpenEvidenceContentError::NotRegular
        }
        ConfinedPathError::PermissionDenied(io_err) => {
            OpenEvidenceContentError::PermissionDenied(io_err)
        }
        ConfinedPathError::Io(io_err) => OpenEvidenceContentError::Io(io_err),
    }
}

fn map_entry_open_error(err: ConfinedOpenError) -> OpenEvidenceContentError {
    match err {
        ConfinedOpenError::Symlink => OpenEvidenceContentError::Symlink,
        ConfinedOpenError::InvalidPath => OpenEvidenceContentError::OutsideRoot,
        ConfinedOpenError::NotRegular => OpenEvidenceContentError::NotRegular,
        ConfinedOpenError::NotFound => OpenEvidenceContentError::NotFound,
        ConfinedOpenError::Io(io_err) if io_err.kind() == io::ErrorKind::PermissionDenied => {
            OpenEvidenceContentError::PermissionDenied(io_err)
        }
        ConfinedOpenError::Io(io_err) => OpenEvidenceContentError::Io(io_err),
    }
}

fn read_meta_json(file: &mut File) -> Result<EvidenceContentMeta, io::Error> {
    let mut raw = Vec::new();
    let mut bounded = file.take(MAX_META_FILE_BYTES + 1);
    let read_bytes = bounded.read_to_end(&mut raw)?;
    if u64::try_from(read_bytes).unwrap_or(u64::MAX) > MAX_META_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "evidence metadata exceeds maximum size",
        ));
    }
    serde_json::from_slice(&raw).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

fn create_owner_only_file(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(OWNER_ONLY_FILE_MODE)
        .open(path)?;
    file.set_permissions(Permissions::from_mode(OWNER_ONLY_FILE_MODE))?;
    Ok(file)
}

fn project_evidence_dir(data_dir: &Path, project_id: &ProjectId) -> Option<PathBuf> {
    let safe_project = validate_stored_file_name(project_id.as_str()).ok()?;
    Some(data_dir.join(EVIDENCE_DIR_NAME).join(safe_project))
}

fn evidence_id_segment(evidence_id: TaskEvidenceId) -> Option<String> {
    let raw = evidence_id.as_i64();
    (raw > 0).then(|| raw.to_string())
}

fn warn_if_shared(path: &Path, previous_access: &PreviousAccess) {
    if let PreviousAccess::Shared { mode } = previous_access {
        warn!(
            path = %path.display(),
            previous_mode = format_args!("{mode:o}"),
            "other accounts had access to this evidence directory, which is now restricted to its owner"
        );
    }
}
