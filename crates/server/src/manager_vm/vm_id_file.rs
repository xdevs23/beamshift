// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::ffi::OsStr;
use std::fmt;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use beamshift_confined_fs::{ConfinedDir, ConfinedPathError};
use beamshift_core::ledger::ConversationId;
use beamshift_core::manager_session::{VmId, VmIdError};
use tracing::warn;

use super::{ManagerVmLeaseError, conversation_dir_name, parse_conversation_dir_id};

const MANAGER_VM_IDS_DIR: &str = "manager-vm-ids";
const VM_ID_FILE_SUFFIX: &str = ".vm-id";
const VM_ID_TEMP_PREFIX: &str = ".vm-id.";

#[must_use]
pub(super) fn vm_ids_root_for(data_dir: &Path) -> PathBuf {
    data_dir.join(MANAGER_VM_IDS_DIR)
}

#[must_use]
pub(super) fn vm_id_file_for(data_dir: &Path, conv_id: ConversationId) -> PathBuf {
    vm_ids_root_for(data_dir).join(format!(
        "{}{}",
        conversation_dir_name(conv_id),
        VM_ID_FILE_SUFFIX
    ))
}

#[must_use]
pub(super) fn parse_vm_id_file_name(name: &str) -> Option<ConversationId> {
    let prefix = name.strip_suffix(VM_ID_FILE_SUFFIX)?;
    parse_conversation_dir_id(prefix)
}

#[must_use]
fn is_stale_vm_id_temp_file_name(name: &str) -> bool {
    name.starts_with(VM_ID_TEMP_PREFIX) && name.len() > VM_ID_TEMP_PREFIX.len()
}

#[derive(Debug)]
pub(super) enum HostVmIdReadError {
    InvalidDir {
        path: PathBuf,
        source: ConfinedPathError,
    },
    NotRegular {
        path: PathBuf,
        source: ConfinedPathError,
    },
    Open {
        path: PathBuf,
        source: io::Error,
    },
    Read {
        path: PathBuf,
        source: io::Error,
    },
    InvalidUtf8 {
        path: PathBuf,
        source: std::str::Utf8Error,
    },
    InvalidVmId {
        path: PathBuf,
        source: VmIdError,
    },
}

impl fmt::Display for HostVmIdReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDir { path, .. } => {
                write!(formatter, "invalid host VM id directory {}", path.display())
            }
            Self::NotRegular { path, .. } => {
                write!(
                    formatter,
                    "host VM id path {} is not a regular file",
                    path.display()
                )
            }
            Self::Open { path, .. } => {
                write!(
                    formatter,
                    "failed to open host VM id file {}",
                    path.display()
                )
            }
            Self::Read { path, .. } => {
                write!(
                    formatter,
                    "failed to read host VM id file {}",
                    path.display()
                )
            }
            Self::InvalidUtf8 { path, .. } => {
                write!(formatter, "host VM id file {} is not UTF-8", path.display())
            }
            Self::InvalidVmId { path, source } => {
                write!(
                    formatter,
                    "host VM id file {} contains invalid VM id: {source}",
                    path.display()
                )
            }
        }
    }
}

impl Error for HostVmIdReadError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidDir { source, .. } | Self::NotRegular { source, .. } => Some(source),
            Self::Open { source, .. } | Self::Read { source, .. } => Some(source),
            Self::InvalidUtf8 { source, .. } => Some(source),
            Self::InvalidVmId { source, .. } => Some(source),
        }
    }
}

pub(super) fn prepare_vm_ids_dir(vm_ids_root: &Path) -> Result<(), ManagerVmLeaseError> {
    let dir = ConfinedDir::ensure_private(vm_ids_root).map_err(|err| {
        ManagerVmLeaseError::PrepareDirectory {
            path: vm_ids_root.to_path_buf(),
            source: io::Error::other(err),
        }
    })?;
    drop(dir);
    Ok(())
}

fn split_parent_and_name(path: &Path) -> Option<(&Path, &OsStr)> {
    let parent = path.parent().filter(|dir| !dir.as_os_str().is_empty())?;
    let name = path.file_name()?;
    Some((parent, name))
}

pub(super) fn remove_vm_id_file(path: &Path) -> Result<(), io::Error> {
    let Some((parent, name)) = split_parent_and_name(path) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "VM id file path must include a parent directory and file name",
        ));
    };
    let dir = match ConfinedDir::open_nofollow(parent) {
        Ok(dir) => dir,
        Err(ConfinedPathError::NotFound) => return Ok(()),
        Err(err) => return Err(io::Error::other(err)),
    };
    dir.remove_file_nofollow(name)
}

fn read_host_vm_id_from_dir(
    dir: &ConfinedDir,
    name: &OsStr,
    path: &Path,
) -> Result<Option<VmId>, HostVmIdReadError> {
    let mut file = match dir.open_regular_file_nofollow(name) {
        Ok(Some(file)) => file,
        Ok(None) => match dir.verify_regular_file_nofollow(name) {
            Err(ConfinedPathError::NotFound) => return Ok(None),
            Err(source) => {
                return Err(HostVmIdReadError::NotRegular {
                    path: path.to_path_buf(),
                    source,
                });
            }
            Ok(()) => match dir.open_regular_file_nofollow(name) {
                Ok(Some(file)) => file,
                Ok(None) => return Ok(None),
                Err(source) => {
                    return Err(HostVmIdReadError::Open {
                        path: path.to_path_buf(),
                        source,
                    });
                }
            },
        },
        Err(source) => {
            return Err(HostVmIdReadError::Open {
                path: path.to_path_buf(),
                source,
            });
        }
    };

    let mut buf = [0_u8; VmId::MAX_LEN + 2];
    let mut bytes_read = 0_usize;
    while bytes_read < buf.len() {
        match file.read(&mut buf[bytes_read..]) {
            Ok(0) => break,
            Ok(count) => bytes_read += count,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(source) => {
                return Err(HostVmIdReadError::Read {
                    path: path.to_path_buf(),
                    source,
                });
            }
        }
    }
    if bytes_read > VmId::MAX_LEN + 1 {
        return Err(HostVmIdReadError::InvalidVmId {
            path: path.to_path_buf(),
            source: VmIdError::TooLong,
        });
    }
    let text = std::str::from_utf8(&buf[..bytes_read]).map_err(|source| {
        HostVmIdReadError::InvalidUtf8 {
            path: path.to_path_buf(),
            source,
        }
    })?;
    let raw = text.strip_suffix('\n').unwrap_or(text);
    let vm_id = VmId::parse(raw).map_err(|source| HostVmIdReadError::InvalidVmId {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(Some(vm_id))
}

pub(super) fn read_host_vm_id_file(path: &Path) -> Result<Option<VmId>, HostVmIdReadError> {
    let Some((parent, name)) = split_parent_and_name(path) else {
        return Err(HostVmIdReadError::InvalidDir {
            path: path.to_path_buf(),
            source: ConfinedPathError::OutsideRoot,
        });
    };
    let dir = match ConfinedDir::open_nofollow(parent) {
        Ok(dir) => dir,
        Err(ConfinedPathError::NotFound) => return Ok(None),
        Err(source) => {
            return Err(HostVmIdReadError::InvalidDir {
                path: parent.to_path_buf(),
                source,
            });
        }
    };
    read_host_vm_id_from_dir(&dir, name, path)
}

pub(super) struct ScannedHostVmIdFile {
    pub(super) conv_id: ConversationId,
    pub(super) path: PathBuf,
    pub(super) vm_id: VmId,
}

pub(super) fn read_host_vm_id_files_readonly(vm_ids_root: &Path) -> Vec<(ConversationId, VmId)> {
    let dir = match ConfinedDir::open_nofollow(vm_ids_root) {
        Ok(dir) => dir,
        Err(ConfinedPathError::NotFound) => return Vec::new(),
        Err(err) => {
            warn!(
                path = %vm_ids_root.display(),
                %err,
                "failed to open host VM id directory for read-only inspection"
            );
            return Vec::new();
        }
    };
    let mut names = match dir.list_entry_names() {
        Ok(names) => names,
        Err(err) => {
            warn!(
                path = %vm_ids_root.display(),
                %err,
                "failed to list host VM id directory for read-only inspection"
            );
            return Vec::new();
        }
    };
    names.sort();

    let mut parsed = Vec::new();
    for name in names {
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(conv_id) = parse_vm_id_file_name(name_str) else {
            continue;
        };
        let path = vm_ids_root.join(&name);
        match read_host_vm_id_from_dir(&dir, &name, &path) {
            Ok(Some(vm_id)) => parsed.push((conv_id, vm_id)),
            Ok(None) => {}
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    path = %path.display(),
                    error = &err as &dyn Error,
                    "ignoring invalid host VM id file during read-only inspection"
                );
            }
        }
    }
    parsed
}

pub(super) fn scan_host_vm_id_files(
    vm_ids_root: &Path,
) -> Result<Vec<ScannedHostVmIdFile>, HostVmIdReadError> {
    let dir = match ConfinedDir::open_nofollow(vm_ids_root) {
        Ok(dir) => dir,
        Err(ConfinedPathError::NotFound) => return Ok(Vec::new()),
        Err(source) => {
            return Err(HostVmIdReadError::InvalidDir {
                path: vm_ids_root.to_path_buf(),
                source,
            });
        }
    };
    let mut names = dir
        .list_entry_names()
        .map_err(|source| HostVmIdReadError::Read {
            path: vm_ids_root.to_path_buf(),
            source,
        })?;
    names.sort();

    let mut scanned = Vec::new();
    for name in names {
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if is_stale_vm_id_temp_file_name(name_str) {
            if let Err(err) = dir.remove_file_nofollow(&name) {
                warn!(
                    path = %vm_ids_root.join(&name).display(),
                    %err,
                    "failed to remove stale host VM id temp file during startup sweep"
                );
            }
            continue;
        }
        let Some(conv_id) = parse_vm_id_file_name(name_str) else {
            continue;
        };
        let path = vm_ids_root.join(&name);
        match read_host_vm_id_from_dir(&dir, &name, &path) {
            Ok(Some(vm_id)) => scanned.push(ScannedHostVmIdFile {
                conv_id,
                path,
                vm_id,
            }),
            Ok(None) => {}
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    path = %path.display(),
                    error = &err as &dyn Error,
                    "unlinking unreadable, invalid, or symlinked host VM id file during startup sweep"
                );
                if let Err(remove_err) = dir.remove_file_nofollow(&name) {
                    warn!(
                        conversation_id = conv_id.as_i64(),
                        path = %path.display(),
                        error = %remove_err,
                        "failed to unlink invalid host VM id entry during startup sweep"
                    );
                }
            }
        }
    }
    Ok(scanned)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    use beamshift_core::ledger::ConversationId;
    use beamshift_core::manager_session::VmId;
    use uuid::Uuid;

    use super::{
        HostVmIdReadError, parse_vm_id_file_name, prepare_vm_ids_dir, read_host_vm_id_file,
        remove_vm_id_file, scan_host_vm_id_files, vm_id_file_for, vm_ids_root_for,
    };

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
            fs::create_dir_all(&path)?;
            Ok(Self(path))
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.0) {
                eprintln!("cleanup failed for {}: {err}", self.0.display());
            }
        }
    }

    #[test]
    fn read_host_vm_id_file_distinguishes_absent_valid_and_untrusted()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = TempDir::new("beamshift-vm-id-file")?;
        let conv_id = ConversationId::new(42);
        let path = vm_id_file_for(&root.0, conv_id);

        assert_eq!(read_host_vm_id_file(&path)?, None);

        prepare_vm_ids_dir(&vm_ids_root_for(&root.0))?;
        assert_eq!(read_host_vm_id_file(&path)?, None);

        fs::write(&path, "vm_abc-123\n")?;
        assert_eq!(
            read_host_vm_id_file(&path)?,
            Some(VmId::parse("vm_abc-123")?)
        );

        fs::write(&path, "vm_no_newline")?;
        assert_eq!(
            read_host_vm_id_file(&path)?,
            Some(VmId::parse("vm_no_newline")?)
        );

        for invalid in [
            "",
            "\n",
            "--all\n",
            "vm 1\n",
            "vm-1\n\n",
            &format!("{}\n", "a".repeat(VmId::MAX_LEN + 1)),
            "vm-ü\n",
        ] {
            fs::write(&path, invalid)?;
            assert!(matches!(
                read_host_vm_id_file(&path),
                Err(HostVmIdReadError::InvalidVmId { .. })
            ));
        }

        fs::write(&path, [0xff, 0xfe])?;
        assert!(matches!(
            read_host_vm_id_file(&path),
            Err(HostVmIdReadError::InvalidUtf8 { .. })
        ));

        let real_target = root.0.join("real-target");
        fs::write(&real_target, "vm-real\n")?;
        remove_vm_id_file(&path)?;
        symlink(&real_target, &path)?;
        assert!(matches!(
            read_host_vm_id_file(&path),
            Err(HostVmIdReadError::NotRegular { .. })
        ));

        remove_vm_id_file(&path)?;
        assert_eq!(read_host_vm_id_file(&path)?, None);
        assert!(real_target.is_file());
        remove_vm_id_file(&path)?;
        Ok(())
    }

    #[test]
    fn scan_host_vm_id_files_rejects_symlink_dir_and_cleans_corrupt_symlink_and_temp_entries()
    -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(
            parse_vm_id_file_name("conv-7.vm-id"),
            Some(ConversationId::new(7))
        );
        assert_eq!(parse_vm_id_file_name("conv-0.vm-id"), None);
        assert_eq!(parse_vm_id_file_name(".vm-id.tmp"), None);
        assert_eq!(parse_vm_id_file_name("conv-7.txt"), None);

        let root = TempDir::new("beamshift-vm-id-scan")?;
        let outside = root.0.join("outside");
        fs::create_dir_all(&outside)?;
        symlink(&outside, vm_ids_root_for(&root.0))?;
        assert!(matches!(
            scan_host_vm_id_files(&vm_ids_root_for(&root.0)),
            Err(HostVmIdReadError::InvalidDir { .. })
        ));

        let clean_root = TempDir::new("beamshift-vm-id-scan-clean")?;
        let vm_ids_root = vm_ids_root_for(&clean_root.0);
        prepare_vm_ids_dir(&vm_ids_root)?;

        let valid_path = vm_id_file_for(&clean_root.0, ConversationId::new(1));
        let corrupt_path = vm_id_file_for(&clean_root.0, ConversationId::new(2));
        let symlink_path = vm_id_file_for(&clean_root.0, ConversationId::new(3));
        let temp_path = vm_ids_root.join(".vm-id.AbC123");
        let external_target = clean_root.0.join("keep-me");

        fs::write(&valid_path, "vm-good-1\n")?;
        fs::write(&corrupt_path, "--all\n")?;
        fs::write(&external_target, "do-not-delete")?;
        symlink(&external_target, &symlink_path)?;
        fs::write(&temp_path, "vm-interrupted\n")?;

        let scanned = scan_host_vm_id_files(&vm_ids_root)?;
        assert_eq!(scanned.len(), 1);
        assert_eq!(scanned[0].conv_id, ConversationId::new(1));
        assert_eq!(scanned[0].vm_id, VmId::parse("vm-good-1")?);
        assert!(valid_path.is_file());
        assert!(!corrupt_path.exists());
        assert!(!symlink_path.exists());
        assert!(!temp_path.exists());
        assert!(external_target.is_file());
        Ok(())
    }
}
