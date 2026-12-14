// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use nix::errno::Errno;
use nix::fcntl::{OFlag, open, openat};
use nix::sys::stat::{FileStat, Mode, SFlag, fchmod, fstat, mkdirat};
use nix::unistd::{SysconfVar, close, mkdir, sysconf};
use tracing::debug;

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

#[derive(Debug)]
pub(crate) struct GuardedFd(RawFd);

impl GuardedFd {
    pub(crate) const fn raw(&self) -> RawFd {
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

pub(crate) enum WalkNofollowError {
    InvalidRelative,
    NotFound,
    PermissionDenied(io::Error),
    Symlink,
    IntermediateNotDirectory(io::Error),
    Io(io::Error),
}

pub(crate) fn has_trailing_slash(path: &Path) -> bool {
    path.as_os_str().as_bytes().ends_with(b"/")
}

pub(crate) fn walk_confined_relative_nofollow(
    root: &Path,
    relative: &Path,
) -> Result<(GuardedFd, FileStat), WalkNofollowError> {
    let mut segments: Vec<&OsStr> = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(segment) => segments.push(segment),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(WalkNofollowError::InvalidRelative);
            }
        }
    }
    let Some((leaf, parents)) = segments.split_last() else {
        return Err(WalkNofollowError::InvalidRelative);
    };

    let mut dir_fd = open_guarded(root, OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC)
        .map_err(map_walk_errno)?;

    for segment in parents {
        let next_fd = openat_guarded(
            dir_fd.raw(),
            segment,
            OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(map_walk_errno)?;
        let stat =
            fstat(next_fd.raw()).map_err(|errno| WalkNofollowError::Io(io::Error::from(errno)))?;
        let file_type = stat.st_mode & SFlag::S_IFMT.bits();
        if file_type == SFlag::S_IFLNK.bits() {
            return Err(WalkNofollowError::Symlink);
        }
        if file_type != SFlag::S_IFDIR.bits() {
            return Err(WalkNofollowError::IntermediateNotDirectory(
                io::Error::from(Errno::ENOTDIR),
            ));
        }
        dir_fd = next_fd;
    }

    let leaf_fd = openat_guarded(
        dir_fd.raw(),
        leaf,
        OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(map_walk_errno)?;

    let stat =
        fstat(leaf_fd.raw()).map_err(|errno| WalkNofollowError::Io(io::Error::from(errno)))?;
    let file_type = stat.st_mode & SFlag::S_IFMT.bits();
    if file_type == SFlag::S_IFLNK.bits() {
        return Err(WalkNofollowError::Symlink);
    }
    Ok((leaf_fd, stat))
}

pub fn open_confined_regular_file(
    root: &Path,
    relative: &Path,
) -> Result<(File, Metadata), ConfinedOpenError> {
    let trailing_slash = has_trailing_slash(relative);
    let (leaf_fd, stat) =
        walk_confined_relative_nofollow(root, relative).map_err(|err| match err {
            WalkNofollowError::InvalidRelative => ConfinedOpenError::InvalidPath,
            WalkNofollowError::NotFound => ConfinedOpenError::NotFound,
            WalkNofollowError::Symlink => ConfinedOpenError::Symlink,
            WalkNofollowError::IntermediateNotDirectory(_) => ConfinedOpenError::NotRegular,
            WalkNofollowError::PermissionDenied(io_err) | WalkNofollowError::Io(io_err) => {
                ConfinedOpenError::Io(io_err)
            }
        })?;

    let file_type = stat.st_mode & SFlag::S_IFMT.bits();
    if trailing_slash || file_type != SFlag::S_IFREG.bits() {
        return Err(ConfinedOpenError::NotRegular);
    }

    let file = File::open(proc_fd_path(leaf_fd.raw())).map_err(ConfinedOpenError::Io)?;
    let metadata = file.metadata().map_err(ConfinedOpenError::Io)?;
    if !metadata.is_file() {
        return Err(ConfinedOpenError::NotRegular);
    }
    Ok((file, metadata))
}

pub fn copy_dir_confined(
    src_root: &Path,
    dst_root: &Path,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<(), io::Error> {
    if is_cancelled() {
        return Err(cancelled_io_error());
    }
    let src_root_fd = match open_guarded(
        src_root,
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
    ) {
        Ok(fd) => fd,
        Err(Errno::ENOENT) => return Ok(()),
        Err(errno) => return Err(io::Error::from(errno)),
    };

    let dst_root_fd = prepare_private_dst_root(dst_root)?;

    let mut pending_dirs = vec![PathBuf::new()];
    let mut copy_buf = vec![0_u8; copy_chunk_size()];
    let mut total_bytes = 0_u64;

    while let Some(rel_dir) = pending_dirs.pop() {
        if is_cancelled() {
            return Err(cancelled_io_error());
        }
        let src_dir = open_confined_dir_rel(&src_root_fd, &rel_dir)?;
        let dst_dir = open_confined_dir_rel(&dst_root_fd, &rel_dir)?;
        let entry_names = collect_dir_entry_names(src_dir.raw(), is_cancelled)?;

        for name in entry_names {
            if is_cancelled() {
                return Err(cancelled_io_error());
            }
            let entry_fd = openat_guarded(
                src_dir.raw(),
                name.as_os_str(),
                OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                Mode::empty(),
            )
            .map_err(io::Error::from)?;
            let stat = fstat(entry_fd.raw()).map_err(io::Error::from)?;
            let file_type = stat.st_mode & SFlag::S_IFMT.bits();
            if file_type == SFlag::S_IFDIR.bits() {
                ensure_confined_subdir(dst_dir.raw(), name.as_os_str())?;
                pending_dirs.push(rel_dir.join(name));
            } else if file_type == SFlag::S_IFREG.bits() {
                let copied = copy_regular_file_confined(
                    &entry_fd,
                    dst_dir.raw(),
                    name.as_os_str(),
                    &mut copy_buf,
                    is_cancelled,
                )?;
                total_bytes = total_bytes.saturating_add(copied);
            }
        }
    }

    debug!(
        src = %src_root.display(),
        dst = %dst_root.display(),
        bytes = total_bytes,
        "copied confined directory"
    );
    Ok(())
}

fn prepare_private_dst_root(dst_root: &Path) -> Result<GuardedFd, io::Error> {
    if let Some(parent) = dst_root.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    match mkdir(dst_root, Mode::S_IRWXU) {
        Ok(()) | Err(Errno::EEXIST) => {}
        Err(errno) => return Err(io::Error::from(errno)),
    }
    let dst_root_fd = open_guarded(
        dst_root,
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
    )
    .map_err(io::Error::from)?;
    let stat = fstat(dst_root_fd.raw()).map_err(io::Error::from)?;
    let mode_bits = Mode::from_bits_truncate(stat.st_mode);
    if mode_bits != Mode::S_IRWXU {
        fchmod(dst_root_fd.raw(), Mode::S_IRWXU).map_err(io::Error::from)?;
        if mode_bits.intersects(Mode::S_IRWXG | Mode::S_IRWXO) {
            debug!(
                path = %dst_root.display(),
                mode = format_args!("{:#o}", mode_bits.bits()),
                "tightened permissions on confined destination directory"
            );
        }
    }
    Ok(dst_root_fd)
}

enum DirFdRef<'a> {
    Borrowed(&'a GuardedFd),
    Owned(GuardedFd),
}

impl DirFdRef<'_> {
    const fn raw(&self) -> RawFd {
        match self {
            Self::Borrowed(fd) => fd.raw(),
            Self::Owned(fd) => fd.raw(),
        }
    }
}

fn open_confined_dir_rel<'a>(
    root_fd: &'a GuardedFd,
    rel: &Path,
) -> Result<DirFdRef<'a>, io::Error> {
    let mut current: Option<GuardedFd> = None;
    for component in rel.components() {
        let Component::Normal(segment) = component else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "relative directory path contains non-normal component",
            ));
        };
        let parent_raw = current.as_ref().map_or(root_fd.raw(), GuardedFd::raw);
        let next = openat_guarded(
            parent_raw,
            segment,
            OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(io::Error::from)?;
        current = Some(next);
    }
    Ok(match current {
        Some(owned) => DirFdRef::Owned(owned),
        None => DirFdRef::Borrowed(root_fd),
    })
}

fn collect_dir_entry_names(
    dir_fd: RawFd,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Vec<OsString>, io::Error> {
    let mut names = Vec::new();
    for entry_result in fs::read_dir(proc_fd_path(dir_fd))? {
        if is_cancelled() {
            return Err(cancelled_io_error());
        }
        names.push(entry_result?.file_name());
    }
    Ok(names)
}

fn ensure_confined_subdir(dst_dir_fd: RawFd, name: &OsStr) -> Result<(), io::Error> {
    match mkdirat(Some(dst_dir_fd), name, Mode::S_IRWXU) {
        Ok(()) | Err(Errno::EEXIST) => {}
        Err(errno) => return Err(io::Error::from(errno)),
    }
    let child_dst_fd = openat_guarded(
        dst_dir_fd,
        name,
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(io::Error::from)?;
    fchmod(child_dst_fd.raw(), Mode::S_IRWXU).map_err(io::Error::from)
}

fn copy_regular_file_confined(
    src_entry_fd: &GuardedFd,
    dst_dir_fd: RawFd,
    name: &OsStr,
    buf: &mut [u8],
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<u64, io::Error> {
    let mut src_file = File::open(proc_fd_path(src_entry_fd.raw()))?;
    if !src_file.metadata()?.is_file() {
        return Ok(0);
    }
    let file_mode = Mode::S_IRUSR | Mode::S_IWUSR;
    let dst_file_fd = openat_guarded(
        dst_dir_fd,
        name,
        OFlag::O_WRONLY
            | OFlag::O_CREAT
            | OFlag::O_EXCL
            | OFlag::O_NOFOLLOW
            | OFlag::O_CLOEXEC
            | OFlag::O_NONBLOCK,
        file_mode,
    )
    .map_err(io::Error::from)?;
    fchmod(dst_file_fd.raw(), file_mode).map_err(io::Error::from)?;
    let mut dst_file = OpenOptions::new()
        .write(true)
        .open(proc_fd_path(dst_file_fd.raw()))?;

    let mut copied = 0_u64;
    loop {
        if is_cancelled() {
            return Err(cancelled_io_error());
        }
        let read_len = match src_file.read(buf) {
            Ok(0) => break,
            Ok(len) => len,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        dst_file.write_all(&buf[..read_len])?;
        copied = copied.saturating_add(u64::try_from(read_len).unwrap_or(u64::MAX));
    }
    Ok(copied)
}

fn copy_chunk_size() -> usize {
    sysconf(SysconfVar::PAGE_SIZE)
        .ok()
        .flatten()
        .and_then(|size| usize::try_from(size).ok())
        .filter(|&size| size > 0)
        .unwrap_or(4096)
}

fn cancelled_io_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::Interrupted,
        "confined directory copy cancelled",
    )
}

pub(crate) fn open_guarded(path: &Path, flags: OFlag) -> nix::Result<GuardedFd> {
    open(path, flags, Mode::empty()).map(GuardedFd)
}

pub(crate) fn openat_guarded(
    dir_fd: RawFd,
    name: &OsStr,
    flags: OFlag,
    mode: Mode,
) -> nix::Result<GuardedFd> {
    openat(Some(dir_fd), name, flags, mode).map(GuardedFd)
}

pub(crate) fn proc_fd_path(fd: RawFd) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{fd}"))
}

fn map_walk_errno(errno: Errno) -> WalkNofollowError {
    match errno {
        Errno::ENOENT => WalkNofollowError::NotFound,
        Errno::ELOOP => WalkNofollowError::Symlink,
        Errno::EACCES | Errno::EPERM => WalkNofollowError::PermissionDenied(io::Error::from(errno)),
        Errno::ENOTDIR => WalkNofollowError::IntermediateNotDirectory(io::Error::from(errno)),
        other => WalkNofollowError::Io(io::Error::from(other)),
    }
}
