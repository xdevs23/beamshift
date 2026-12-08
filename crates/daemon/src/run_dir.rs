// SPDX-License-Identifier: AGPL-3.0-only

use std::env;
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

const OWNER_ONLY_DIR_MODE: u32 = 0o700;
const OWNER_ONLY_FILE_MODE: u32 = 0o600;
const PERMISSION_BITS: u32 = 0o7777;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunDirectory {
    path: PathBuf,
}

impl RunDirectory {
    #[must_use]
    pub fn new(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join("run"),
        }
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub fn socket_path(&self) -> PathBuf {
        self.path.join("daemon.sock")
    }

    #[must_use]
    pub fn hostdo_socket_path(&self) -> PathBuf {
        self.path.join("hostdo-approvals.sock")
    }

    #[must_use]
    pub fn lock_path(&self) -> PathBuf {
        self.path.join("daemon.lock")
    }

    #[must_use]
    pub fn log_path(&self) -> PathBuf {
        self.path.join("daemon.log")
    }

    /// # Errors
    /// Returns the I/O error if the directory cannot be created or restricted to its owner.
    pub fn create(&self) -> io::Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        match DirBuilder::new()
            .mode(OWNER_ONLY_DIR_MODE)
            .create(&self.path)
        {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
        let metadata = fs::metadata(&self.path)?;
        if !metadata.is_dir() {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        restrict_to_owner(&self.path, &metadata, OWNER_ONLY_DIR_MODE)
    }

    /// # Errors
    /// Returns the I/O error if the file cannot be opened or restricted to its owner.
    pub fn open_log(&self) -> io::Result<File> {
        open_owner_only(
            &self.log_path(),
            OpenOptions::new().create(true).append(true),
        )
    }

    /// # Errors
    /// Returns the I/O error if the file cannot be opened or restricted to its owner.
    pub fn open_lock(&self) -> io::Result<File> {
        open_owner_only(
            &self.lock_path(),
            OpenOptions::new().create(true).write(true).truncate(false),
        )
    }
}

/// # Errors
/// Returns the I/O error if the permissions cannot be changed.
pub fn restrict_socket_to_owner(path: &Path) -> io::Result<()> {
    fs::set_permissions(path, Permissions::from_mode(OWNER_ONLY_FILE_MODE))
}

#[must_use]
pub fn default_data_dir() -> PathBuf {
    env::var_os("XDG_DATA_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".local/share"))
        })
        .unwrap_or_else(|| PathBuf::from(".local/share"))
        .join("beamshift")
}

fn open_owner_only(path: &Path, options: &mut OpenOptions) -> io::Result<File> {
    let file = options.mode(OWNER_ONLY_FILE_MODE).open(path)?;
    restrict_to_owner(path, &file.metadata()?, OWNER_ONLY_FILE_MODE)?;
    Ok(file)
}

fn restrict_to_owner(path: &Path, metadata: &fs::Metadata, owner_only_mode: u32) -> io::Result<()> {
    if metadata.permissions().mode() & PERMISSION_BITS == owner_only_mode {
        return Ok(());
    }
    fs::set_permissions(path, Permissions::from_mode(owner_only_mode))
}
