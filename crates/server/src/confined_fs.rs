// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::RawFd;
use std::path::{Component, Path, PathBuf};

use nix::errno::Errno;
use nix::fcntl::{OFlag, open, openat};
use nix::sys::stat::{Mode, SFlag, fchmod, fstat, mkdirat};
use nix::unistd::close;
use tracing::debug;

use crate::private_files::{PreviousAccess, create_private_dir};

#[derive(Debug)]
pub enum ConfinedOpenError {
    InvalidPath,
    NotFound,
    Symlink,
    NotRegular,
    Io(io::Error),
}

impl fmt::Display for ConfinedOpenError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath => formatter.write_str("path is not a safe relative path"),
            Self::NotFound => formatter.write_str("file not found"),
            Self::Symlink => formatter.write_str("path contains or targets a symbolic link"),
            Self::NotRegular => formatter.write_str("path is not a regular file"),
            Self::Io(err) => err.fmt(formatter),
        }
    }
}

impl Error for ConfinedOpenError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::InvalidPath | Self::NotFound | Self::Symlink | Self::NotRegular => None,
        }
    }
}

struct GuardedFd(RawFd);

impl GuardedFd {
    const fn raw(&self) -> RawFd {
        self.0
    }
}

impl Drop for GuardedFd {
    fn drop(&mut self) {
        if let Err(err) = close(self.0) {
            debug!(fd = self.0, %err, "failed to close confined file descriptor");
        }
    }
}

/// # Errors
pub fn open_confined_regular_file(root: &Path, relative: &Path) -> Result<File, ConfinedOpenError> {
    let mut segments: Vec<&OsStr> = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(segment) => segments.push(segment),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(ConfinedOpenError::InvalidPath);
            }
        }
    }
    let Some((leaf, parents)) = segments.split_last() else {
        return Err(ConfinedOpenError::InvalidPath);
    };

    let mut dir_fd = open_guarded(
        root,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
    )
    .map_err(map_open_errno)?;

    for segment in parents {
        dir_fd = openat_guarded(
            dir_fd.raw(),
            segment,
            OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(map_open_errno)?;
    }

    let leaf_fd = openat_guarded(
        dir_fd.raw(),
        leaf,
        OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(map_open_errno)?;

    let stat =
        fstat(leaf_fd.raw()).map_err(|errno| ConfinedOpenError::Io(io::Error::from(errno)))?;
    let file_type = stat.st_mode & SFlag::S_IFMT.bits();
    if file_type == SFlag::S_IFLNK.bits() {
        return Err(ConfinedOpenError::Symlink);
    }
    if file_type != SFlag::S_IFREG.bits() {
        return Err(ConfinedOpenError::NotRegular);
    }

    let file = File::open(proc_fd_path(leaf_fd.raw())).map_err(ConfinedOpenError::Io)?;
    let metadata = file.metadata().map_err(ConfinedOpenError::Io)?;
    if !metadata.is_file() {
        return Err(ConfinedOpenError::NotRegular);
    }
    Ok(file)
}

/// # Errors
pub fn copy_dir_confined(src_root: &Path, dst_root: &Path) -> Result<(), io::Error> {
    let src_fd = match open_guarded(
        src_root,
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
    ) {
        Ok(fd) => fd,
        Err(Errno::ENOENT) => return Ok(()),
        Err(errno) => return Err(io::Error::from(errno)),
    };

    let previous = create_private_dir(dst_root)?;
    if let PreviousAccess::Shared { mode } = previous {
        debug!(
            path = %dst_root.display(),
            mode = format_args!("{mode:#o}"),
            "tightened permissions on copied manager session directory"
        );
    }

    let dst_fd = open_guarded(
        dst_root,
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
    )
    .map_err(io::Error::from)?;

    let mut total_bytes = 0_u64;
    copy_dir_fd(&src_fd, &dst_fd, &mut total_bytes)?;
    debug!(
        src = %src_root.display(),
        dst = %dst_root.display(),
        bytes = total_bytes,
        "copied confined directory"
    );
    Ok(())
}

fn copy_dir_fd(
    src_fd: &GuardedFd,
    dst_fd: &GuardedFd,
    total_bytes: &mut u64,
) -> Result<(), io::Error> {
    for entry_result in fs::read_dir(proc_fd_path(src_fd.raw()))? {
        let entry = entry_result?;
        let name = entry.file_name();
        let entry_fd = openat_guarded(
            src_fd.raw(),
            name.as_os_str(),
            OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(io::Error::from)?;
        let stat = fstat(entry_fd.raw()).map_err(io::Error::from)?;
        let file_type = stat.st_mode & SFlag::S_IFMT.bits();
        if file_type == SFlag::S_IFDIR.bits() {
            let child_src_fd = open_guarded(
                &proc_fd_path(entry_fd.raw()),
                OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            )
            .map_err(io::Error::from)?;
            match mkdirat(Some(dst_fd.raw()), name.as_os_str(), Mode::S_IRWXU) {
                Ok(()) | Err(Errno::EEXIST) => {}
                Err(errno) => return Err(io::Error::from(errno)),
            }
            let child_dst_fd = openat_guarded(
                dst_fd.raw(),
                name.as_os_str(),
                OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
                Mode::empty(),
            )
            .map_err(io::Error::from)?;
            fchmod(child_dst_fd.raw(), Mode::S_IRWXU).map_err(io::Error::from)?;
            copy_dir_fd(&child_src_fd, &child_dst_fd, total_bytes)?;
        } else if file_type == SFlag::S_IFREG.bits() {
            let mut src_file = File::open(proc_fd_path(entry_fd.raw()))?;
            if !src_file.metadata()?.is_file() {
                continue;
            }
            let file_mode = Mode::S_IRUSR | Mode::S_IWUSR;
            let dst_file_fd = openat_guarded(
                dst_fd.raw(),
                name.as_os_str(),
                OFlag::O_WRONLY
                    | OFlag::O_CREAT
                    | OFlag::O_TRUNC
                    | OFlag::O_NOFOLLOW
                    | OFlag::O_CLOEXEC,
                file_mode,
            )
            .map_err(io::Error::from)?;
            fchmod(dst_file_fd.raw(), file_mode).map_err(io::Error::from)?;
            let mut dst_file = OpenOptions::new()
                .write(true)
                .open(proc_fd_path(dst_file_fd.raw()))?;
            let copied = io::copy(&mut src_file, &mut dst_file)?;
            *total_bytes = total_bytes.saturating_add(copied);
        }
    }
    Ok(())
}

fn open_guarded(path: &Path, flags: OFlag) -> nix::Result<GuardedFd> {
    open(path, flags, Mode::empty()).map(GuardedFd)
}

fn openat_guarded(dir_fd: RawFd, name: &OsStr, flags: OFlag, mode: Mode) -> nix::Result<GuardedFd> {
    openat(Some(dir_fd), name, flags, mode).map(GuardedFd)
}

fn proc_fd_path(fd: RawFd) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{fd}"))
}

fn map_open_errno(errno: Errno) -> ConfinedOpenError {
    match errno {
        Errno::ENOENT => ConfinedOpenError::NotFound,
        Errno::ELOOP => ConfinedOpenError::Symlink,
        Errno::ENOTDIR => ConfinedOpenError::NotRegular,
        other => ConfinedOpenError::Io(io::Error::from(other)),
    }
}
