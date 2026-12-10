// SPDX-License-Identifier: AGPL-3.0-only

use std::fs::{self, DirBuilder, Metadata, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use tracing::warn;
use uuid::Uuid;

const OWNER_ONLY_DIR_MODE: u32 = 0o700;
const OWNER_ONLY_FILE_MODE: u32 = 0o600;
const PERMISSION_BITS: u32 = 0o7777;
const GROUP_AND_OTHER_BITS: u32 = 0o077;

pub enum PreviousAccess {
    OwnerOnly,
    Shared { mode: u32 },
}

pub struct PrivateFileContent {
    pub bytes: Vec<u8>,
    pub previous_access: PreviousAccess,
}

pub fn create_private_dir(dir: &Path) -> io::Result<PreviousAccess> {
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Err(err) = create_new_private_dir(dir)
        && err.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(err);
    }
    let metadata = fs::metadata(dir)?;
    if !metadata.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    restrict_dir_to_owner(dir, &metadata)
}

pub fn create_new_private_dir(dir: &Path) -> io::Result<()> {
    DirBuilder::new().mode(OWNER_ONLY_DIR_MODE).create(dir)
}

pub fn restrict_dir_to_owner(dir: &Path, metadata: &Metadata) -> io::Result<PreviousAccess> {
    restrict_to_owner(dir, metadata, OWNER_ONLY_DIR_MODE)
}

pub fn read_private_file(path: &Path) -> io::Result<PrivateFileContent> {
    let metadata = fs::metadata(path)?;
    if metadata.is_dir() {
        return Err(io::ErrorKind::IsADirectory.into());
    }
    let previous_access = restrict_to_owner(path, &metadata, OWNER_ONLY_FILE_MODE)?;
    Ok(PrivateFileContent {
        bytes: fs::read(path)?,
        previous_access,
    })
}

pub fn write_private_file(path: &Path, content: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(OWNER_ONLY_FILE_MODE)
        .open(path)?;
    file.set_permissions(Permissions::from_mode(OWNER_ONLY_FILE_MODE))?;
    file.write_all(content)?;
    file.flush()
}

pub fn write_private_file_atomic(path: &Path, content: &[u8]) -> io::Result<()> {
    let temp_path = atomic_temp_path(path)?;
    let write_outcome = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(OWNER_ONLY_FILE_MODE)
            .open(&temp_path)?;
        file.set_permissions(Permissions::from_mode(OWNER_ONLY_FILE_MODE))?;
        file.write_all(content)?;
        file.sync_all()
    })();
    if let Err(err) = write_outcome {
        cleanup_temp_file(&temp_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(&temp_path, path) {
        cleanup_temp_file(&temp_path);
        return Err(err);
    }
    Ok(())
}

fn atomic_temp_path(path: &Path) -> io::Result<PathBuf> {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;
    let temp_name = format!(".{file_name}.{}.tmp", Uuid::new_v4());
    Ok(match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(temp_name),
        _ => PathBuf::from(temp_name),
    })
}

fn cleanup_temp_file(path: &Path) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        warn!(path = %path.display(), %err, "failed to remove temporary private file");
    }
}

fn restrict_to_owner(
    path: &Path,
    metadata: &Metadata,
    owner_only_mode: u32,
) -> io::Result<PreviousAccess> {
    let mode = metadata.permissions().mode() & PERMISSION_BITS;
    if mode != owner_only_mode {
        fs::set_permissions(path, Permissions::from_mode(owner_only_mode))?;
    }
    Ok(if mode & GROUP_AND_OTHER_BITS == 0 {
        PreviousAccess::OwnerOnly
    } else {
        PreviousAccess::Shared { mode }
    })
}
