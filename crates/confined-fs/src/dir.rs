// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use nix::errno::Errno;
use nix::fcntl::{AtFlags, OFlag, renameat};
use nix::sys::stat::{Mode, SFlag, fchmod, fstat, mkdirat};
use nix::unistd::{UnlinkatFlags, linkat, mkdir, unlinkat};
use tracing::{debug, warn};

use crate::confined::{GuardedFd, open_guarded, openat_guarded, proc_fd_path};
use crate::root::{ConfinedPathError, map_path_io_error, trim_trailing_slashes};

const PRIVATE_FILE_MODE: Mode = Mode::S_IRUSR.union(Mode::S_IWUSR);

#[derive(Debug)]
pub enum ConfinedFileMoveError {
    InvalidName,
    NotFound,
    AlreadyExists,
    Symlink,
    NotRegular,
    Io(io::Error),
}

impl fmt::Display for ConfinedFileMoveError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName => formatter.write_str("file name is not a single path segment"),
            Self::NotFound => formatter.write_str("source file not found"),
            Self::AlreadyExists => formatter.write_str("destination file already exists"),
            Self::Symlink => formatter.write_str("file path is a symbolic link"),
            Self::NotRegular => formatter.write_str("file path is not a regular file"),
            Self::Io(err) => err.fmt(formatter),
        }
    }
}

impl Error for ConfinedFileMoveError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::InvalidName
            | Self::NotFound
            | Self::AlreadyExists
            | Self::Symlink
            | Self::NotRegular => None,
        }
    }
}

#[derive(Debug)]
pub struct ConfinedDir {
    fd: GuardedFd,
    path: PathBuf,
}

impl ConfinedDir {
    pub fn open_nofollow(path: &Path) -> Result<Self, ConfinedPathError> {
        let trimmed = trim_trailing_slashes(path);
        let path_fd = open_guarded(
            trimmed,
            OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        )
        .map_err(map_errno_to_path_error)?;
        Self::from_verified_path_fd(&path_fd)
    }

    pub fn ensure_private(path: &Path) -> Result<Self, ConfinedPathError> {
        let trimmed = trim_trailing_slashes(path);
        if let Some(parent) = trimmed.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(map_path_io_error)?;
        }
        match mkdir(trimmed, Mode::S_IRWXU) {
            Ok(()) | Err(Errno::EEXIST) => {}
            Err(errno) => return Err(map_errno_to_path_error(errno)),
        }
        let dir = Self::open_nofollow(trimmed)?;
        tighten_dir_mode(&dir.fd, &dir.path)?;
        Ok(dir)
    }

    pub fn open_subdir_nofollow(&self, name: &OsStr) -> Result<Self, ConfinedPathError> {
        if !is_single_normal_name(name) {
            return Err(ConfinedPathError::OutsideRoot);
        }
        let child_path_fd = openat_guarded(
            self.fd.raw(),
            name,
            OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(map_errno_to_path_error)?;
        Self::from_verified_path_fd(&child_path_fd)
    }

    pub fn open_regular_file_nofollow(&self, name: &OsStr) -> Result<Option<File>, io::Error> {
        if !is_single_normal_name(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "file name is not a single path segment",
            ));
        }
        let path_fd = match openat_guarded(
            self.fd.raw(),
            name,
            OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::ENOENT | Errno::ELOOP) => return Ok(None),
            Err(errno) => return Err(io::Error::from(errno)),
        };
        let stat = fstat(path_fd.raw()).map_err(io::Error::from)?;
        let file_type = stat.st_mode & SFlag::S_IFMT.bits();
        if file_type != SFlag::S_IFREG.bits() {
            return Ok(None);
        }
        let file = File::open(proc_fd_path(path_fd.raw()))?;
        if !file.metadata()?.is_file() {
            return Ok(None);
        }
        Ok(Some(file))
    }

    pub fn write_new_private_file(
        &self,
        name: &OsStr,
        reader: &mut impl Read,
    ) -> Result<u64, io::Error> {
        if !is_single_normal_name(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "file name is not a single path segment",
            ));
        }
        let dst_fd = openat_guarded(
            self.fd.raw(),
            name,
            OFlag::O_WRONLY
                | OFlag::O_CREAT
                | OFlag::O_EXCL
                | OFlag::O_NOFOLLOW
                | OFlag::O_CLOEXEC
                | OFlag::O_NONBLOCK,
            PRIVATE_FILE_MODE,
        )
        .map_err(io::Error::from)?;
        if let Err(errno) = fchmod(dst_fd.raw(), PRIVATE_FILE_MODE) {
            drop(dst_fd);
            unlink_logged(self.fd.raw(), name, "file after mode restriction error");
            return Err(io::Error::from(errno));
        }
        let mut output = match OpenOptions::new()
            .write(true)
            .open(proc_fd_path(dst_fd.raw()))
        {
            Ok(file) => file,
            Err(err) => {
                drop(dst_fd);
                unlink_logged(self.fd.raw(), name, "file after open error");
                return Err(err);
            }
        };
        match io::copy(reader, &mut output).and_then(|copied| output.flush().map(|()| copied)) {
            Ok(copied) => Ok(copied),
            Err(err) => {
                drop(output);
                drop(dst_fd);
                unlink_logged(self.fd.raw(), name, "partially written file");
                Err(err)
            }
        }
    }

    pub fn ensure_subdir(&self, name: &OsStr) -> Result<Self, ConfinedPathError> {
        let default_mode =
            Mode::S_IRWXU | Mode::S_IRGRP | Mode::S_IXGRP | Mode::S_IROTH | Mode::S_IXOTH;
        self.ensure_subdir_with_mode(name, default_mode, false)
    }

    pub fn ensure_private_subdir(&self, name: &OsStr) -> Result<Self, ConfinedPathError> {
        self.ensure_subdir_with_mode(name, Mode::S_IRWXU, true)
    }

    fn ensure_subdir_with_mode(
        &self,
        name: &OsStr,
        mode: Mode,
        tighten_existing: bool,
    ) -> Result<Self, ConfinedPathError> {
        if !is_single_normal_name(name) {
            return Err(ConfinedPathError::OutsideRoot);
        }
        match mkdirat(Some(self.fd.raw()), name, mode) {
            Ok(()) | Err(Errno::EEXIST) => {}
            Err(errno) => return Err(map_errno_to_path_error(errno)),
        }
        let child_path_fd = openat_guarded(
            self.fd.raw(),
            name,
            OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(map_errno_to_path_error)?;
        let dir = Self::from_verified_path_fd(&child_path_fd)?;
        if tighten_existing {
            tighten_dir_mode(&dir.fd, &dir.path)?;
        }
        Ok(dir)
    }

    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.path
    }

    pub(crate) const fn raw_fd(&self) -> RawFd {
        self.fd.raw()
    }

    pub fn list_entry_names(&self) -> Result<Vec<OsString>, io::Error> {
        let mut names = Vec::new();
        for entry in fs::read_dir(proc_fd_path(self.fd.raw()))? {
            names.push(entry?.file_name());
        }
        Ok(names)
    }

    pub fn verify_regular_file_nofollow(&self, name: &OsStr) -> Result<(), ConfinedPathError> {
        if !is_single_normal_name(name) {
            return Err(ConfinedPathError::OutsideRoot);
        }
        let file_fd = openat_guarded(
            self.fd.raw(),
            name,
            OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(map_errno_to_path_error)?;
        let stat = fstat(file_fd.raw()).map_err(map_errno_to_path_error)?;
        let file_type = stat.st_mode & SFlag::S_IFMT.bits();
        if file_type == SFlag::S_IFLNK.bits() {
            return Err(ConfinedPathError::Symlink);
        }
        if file_type != SFlag::S_IFREG.bits() {
            return Err(ConfinedPathError::NotRegular);
        }
        Ok(())
    }

    pub fn remove_file_nofollow(&self, name: &OsStr) -> Result<(), io::Error> {
        if !is_single_normal_name(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "file name is not a single path segment",
            ));
        }
        match unlinkat(Some(self.fd.raw()), name, UnlinkatFlags::NoRemoveDir) {
            Ok(()) | Err(Errno::ENOENT) => Ok(()),
            Err(errno) => Err(io::Error::from(errno)),
        }
    }

    pub fn move_regular_file_non_overwriting(
        &self,
        src_name: &OsStr,
        dst_dir: &Self,
        dst_name: &OsStr,
    ) -> Result<(), ConfinedFileMoveError> {
        if !is_single_normal_name(src_name) || !is_single_normal_name(dst_name) {
            return Err(ConfinedFileMoveError::InvalidName);
        }
        let src_path_fd = openat_guarded(
            self.fd.raw(),
            src_name,
            OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(map_move_open_errno)?;
        verify_fd_is_regular(src_path_fd.raw())?;
        drop(src_path_fd);

        match linkat(
            Some(self.fd.raw()),
            src_name,
            Some(dst_dir.fd.raw()),
            dst_name,
            AtFlags::empty(),
        ) {
            Ok(()) => {
                if let Err(errno) =
                    unlinkat(Some(self.fd.raw()), src_name, UnlinkatFlags::NoRemoveDir)
                {
                    unlink_logged(dst_dir.fd.raw(), dst_name, "linked file after unlink error");
                    return Err(ConfinedFileMoveError::Io(io::Error::from(errno)));
                }
                Ok(())
            }
            Err(Errno::EEXIST) => Err(ConfinedFileMoveError::AlreadyExists),
            Err(Errno::EXDEV | Errno::EPERM | Errno::EOPNOTSUPP) => {
                copy_regular_file_non_overwriting_and_unlink(self, src_name, dst_dir, dst_name)
            }
            Err(errno) => Err(ConfinedFileMoveError::Io(io::Error::from(errno))),
        }
    }

    pub fn move_regular_file_replacing(
        &self,
        src_name: &OsStr,
        dst_dir: &Self,
        dst_name: &OsStr,
    ) -> Result<(), ConfinedFileMoveError> {
        if !is_single_normal_name(src_name) || !is_single_normal_name(dst_name) {
            return Err(ConfinedFileMoveError::InvalidName);
        }
        let src_fd = openat_guarded(
            self.fd.raw(),
            src_name,
            OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK,
            Mode::empty(),
        )
        .map_err(map_move_open_errno)?;
        verify_fd_is_regular(src_fd.raw())?;

        match renameat(
            Some(self.fd.raw()),
            src_name,
            Some(dst_dir.fd.raw()),
            dst_name,
        ) {
            Ok(()) => {
                let moved_fd = openat_guarded(
                    dst_dir.fd.raw(),
                    dst_name,
                    OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                    Mode::empty(),
                )
                .map_err(map_move_open_errno)?;
                if let Err(err) = verify_fd_is_regular(moved_fd.raw()) {
                    unlink_logged(dst_dir.fd.raw(), dst_name, "non-regular rolled-back file");
                    return Err(err);
                }
                Ok(())
            }
            Err(Errno::EXDEV) => {
                copy_fd_to_private_file_replacing(&src_fd, dst_dir, dst_name)?;
                drop(src_fd);
                unlinkat(Some(self.fd.raw()), src_name, UnlinkatFlags::NoRemoveDir)
                    .map_err(|errno| ConfinedFileMoveError::Io(io::Error::from(errno)))
            }
            Err(errno) => Err(ConfinedFileMoveError::Io(io::Error::from(errno))),
        }
    }

    pub(crate) fn from_verified_path_fd(path_fd: &GuardedFd) -> Result<Self, ConfinedPathError> {
        let stat = fstat(path_fd.raw()).map_err(map_errno_to_path_error)?;
        let file_type = stat.st_mode & SFlag::S_IFMT.bits();
        if file_type == SFlag::S_IFLNK.bits() {
            return Err(ConfinedPathError::Symlink);
        }
        let resolved = fs::read_link(proc_fd_path(path_fd.raw())).map_err(map_path_io_error)?;
        if file_type != SFlag::S_IFDIR.bits() {
            return Err(ConfinedPathError::NotDirectory(resolved));
        }
        let dir_fd = open_guarded(
            &proc_fd_path(path_fd.raw()),
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        )
        .map_err(map_errno_to_path_error)?;
        Ok(Self {
            fd: dir_fd,
            path: resolved,
        })
    }
}

fn copy_regular_file_non_overwriting_and_unlink(
    src_dir: &ConfinedDir,
    src_name: &OsStr,
    dst_dir: &ConfinedDir,
    dst_name: &OsStr,
) -> Result<(), ConfinedFileMoveError> {
    let src_fd = openat_guarded(
        src_dir.fd.raw(),
        src_name,
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK,
        Mode::empty(),
    )
    .map_err(map_move_open_errno)?;
    verify_fd_is_regular(src_fd.raw())?;

    let dst_fd = openat_guarded(
        dst_dir.fd.raw(),
        dst_name,
        OFlag::O_WRONLY
            | OFlag::O_CREAT
            | OFlag::O_EXCL
            | OFlag::O_NOFOLLOW
            | OFlag::O_CLOEXEC
            | OFlag::O_NONBLOCK,
        PRIVATE_FILE_MODE,
    )
    .map_err(|errno| match errno {
        Errno::EEXIST => ConfinedFileMoveError::AlreadyExists,
        other => ConfinedFileMoveError::Io(io::Error::from(other)),
    })?;
    if let Err(err) = copy_verified_fds(&src_fd, &dst_fd) {
        drop(dst_fd);
        unlink_logged(dst_dir.fd.raw(), dst_name, "partially copied file");
        return Err(ConfinedFileMoveError::Io(err));
    }
    drop(dst_fd);
    drop(src_fd);
    if let Err(errno) = unlinkat(Some(src_dir.fd.raw()), src_name, UnlinkatFlags::NoRemoveDir) {
        unlink_logged(dst_dir.fd.raw(), dst_name, "copied file after unlink error");
        return Err(ConfinedFileMoveError::Io(io::Error::from(errno)));
    }
    Ok(())
}

fn copy_fd_to_private_file_replacing(
    src_fd: &GuardedFd,
    dst_dir: &ConfinedDir,
    dst_name: &OsStr,
) -> Result<(), ConfinedFileMoveError> {
    let dst_fd = openat_guarded(
        dst_dir.fd.raw(),
        dst_name,
        OFlag::O_WRONLY
            | OFlag::O_CREAT
            | OFlag::O_TRUNC
            | OFlag::O_NOFOLLOW
            | OFlag::O_CLOEXEC
            | OFlag::O_NONBLOCK,
        PRIVATE_FILE_MODE,
    )
    .map_err(map_move_open_errno)?;
    copy_verified_fds(src_fd, &dst_fd).map_err(ConfinedFileMoveError::Io)
}

fn copy_verified_fds(src_fd: &GuardedFd, dst_fd: &GuardedFd) -> io::Result<()> {
    fchmod(dst_fd.raw(), PRIVATE_FILE_MODE).map_err(io::Error::from)?;
    let mut input = File::open(proc_fd_path(src_fd.raw()))?;
    let mut output = OpenOptions::new()
        .write(true)
        .open(proc_fd_path(dst_fd.raw()))?;
    let copied_bytes = io::copy(&mut input, &mut output)?;
    output.flush()?;
    debug!(copied_bytes, "copied confined regular file across devices");
    Ok(())
}

fn tighten_dir_mode(fd: &GuardedFd, path: &Path) -> Result<(), ConfinedPathError> {
    let stat = fstat(fd.raw()).map_err(map_errno_to_path_error)?;
    let mode_bits = Mode::from_bits_truncate(stat.st_mode);
    if mode_bits != Mode::S_IRWXU {
        fchmod(fd.raw(), Mode::S_IRWXU).map_err(map_errno_to_path_error)?;
        if mode_bits.intersects(Mode::S_IRWXG | Mode::S_IRWXO) {
            debug!(
                path = %path.display(),
                mode = format_args!("{:#o}", mode_bits.bits()),
                "tightened permissions on confined directory"
            );
        }
    }
    Ok(())
}

fn verify_fd_is_regular(fd: RawFd) -> Result<(), ConfinedFileMoveError> {
    let stat = fstat(fd).map_err(|errno| ConfinedFileMoveError::Io(io::Error::from(errno)))?;
    let file_type = stat.st_mode & SFlag::S_IFMT.bits();
    if file_type == SFlag::S_IFLNK.bits() {
        return Err(ConfinedFileMoveError::Symlink);
    }
    if file_type != SFlag::S_IFREG.bits() {
        return Err(ConfinedFileMoveError::NotRegular);
    }
    Ok(())
}

pub(crate) fn is_single_normal_name(name: &OsStr) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.contains(&b'/') || bytes.contains(&0) {
        return false;
    }
    let mut components = Path::new(name).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

fn map_errno_to_path_error(errno: Errno) -> ConfinedPathError {
    match errno {
        Errno::ELOOP => ConfinedPathError::Symlink,
        other => map_path_io_error(io::Error::from(other)),
    }
}

fn map_move_open_errno(errno: Errno) -> ConfinedFileMoveError {
    match errno {
        Errno::ENOENT => ConfinedFileMoveError::NotFound,
        Errno::ELOOP => ConfinedFileMoveError::Symlink,
        other => ConfinedFileMoveError::Io(io::Error::from(other)),
    }
}

fn unlink_logged(dir_fd: RawFd, name: &OsStr, label: &'static str) {
    if let Err(errno) = unlinkat(Some(dir_fd), name, UnlinkatFlags::NoRemoveDir)
        && errno != Errno::ENOENT
    {
        warn!(
            name = %Path::new(name).display(),
            err = %io::Error::from(errno),
            "failed to remove {label}"
        );
    }
}
