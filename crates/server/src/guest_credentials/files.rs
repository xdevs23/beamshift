// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use tracing::warn;

use crate::private_files::{PreviousAccess, create_private_dir, write_private_file_atomic};

use super::{CredentialOwner, GuestCredentialsError, GuestService};

const TAB_PREFIX: &str = "tab-";
const VM_PREFIX: &str = "vm-";
const CONVERSATION_PREFIX: &str = "conv-";
const DISCOVERY_PREFIX: &str = "discover-";
const FILE_SUFFIX: &str = ".json";

pub(super) fn service_dir(root_dir: &Path, service: GuestService) -> PathBuf {
    root_dir.join(service.dir_name())
}

pub(super) fn owner_file_name(owner: &CredentialOwner) -> String {
    match owner {
        CredentialOwner::Tab(tab_id) => hashed_filename(TAB_PREFIX, tab_id.as_str()),
        CredentialOwner::Vm(vm_id) => hashed_filename(VM_PREFIX, vm_id),
        CredentialOwner::ManagerConversation(conv_id) => {
            format!("{CONVERSATION_PREFIX}{}{FILE_SUFFIX}", conv_id.as_i64())
        }
        CredentialOwner::Discovery(discovery_id) => {
            format!("{DISCOVERY_PREFIX}{discovery_id}{FILE_SUFFIX}")
        }
    }
}

pub(super) fn owner_host_file_path(
    root_dir: &Path,
    service: GuestService,
    owner: &CredentialOwner,
) -> PathBuf {
    service_dir(root_dir, service).join(owner_file_name(owner))
}

pub(super) fn is_managed_filename(file_name: &OsStr) -> bool {
    let Some(name) = file_name.to_str() else {
        return false;
    };
    let Some(stem) = name.strip_suffix(FILE_SUFFIX) else {
        return false;
    };
    stem.strip_prefix(TAB_PREFIX)
        .or_else(|| stem.strip_prefix(VM_PREFIX))
        .or_else(|| stem.strip_prefix(CONVERSATION_PREFIX))
        .or_else(|| stem.strip_prefix(DISCOVERY_PREFIX))
        .is_some_and(|rest| !rest.is_empty())
}

pub(super) fn init_credential_dirs(root_dir: &Path) -> Result<(), GuestCredentialsError> {
    ensure_private_dir(root_dir)?;
    for service in GuestService::ALL {
        ensure_private_dir(&service_dir(root_dir, service))?;
    }
    Ok(())
}

pub(super) fn write_credential_file(
    dir_to_ensure: Option<&Path>,
    path: &Path,
    payload: &[u8],
) -> Result<(), GuestCredentialsError> {
    if let Some(dir) = dir_to_ensure {
        ensure_private_dir(dir)?;
    }
    write_private_file_atomic(path, payload).map_err(|source| GuestCredentialsError::WriteFile {
        path: path.to_path_buf(),
        source,
    })
}

pub(super) fn read_optional_file(path: &Path) -> Result<Option<Vec<u8>>, GuestCredentialsError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(GuestCredentialsError::ReadFile {
            path: path.to_path_buf(),
            source,
        }),
    }
}

pub(super) fn remove_files(paths: &[PathBuf]) {
    let mut removed = HashSet::with_capacity(paths.len());
    for path in paths {
        if !removed.insert(path.as_path()) {
            continue;
        }
        remove_single_file(path);
    }
}

pub(super) fn sweep_untracked_files(dir: &Path, kept_filenames: &HashSet<OsString>) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return,
        Err(err) => {
            warn!(
                path = %dir.display(),
                %err,
                "failed to list guest credential runtime directory"
            );
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                warn!(%err, "failed to read guest credential directory entry");
                continue;
            }
        };
        let file_name = entry.file_name();
        if !is_managed_filename(&file_name) || kept_filenames.contains(&file_name) {
            continue;
        }
        remove_single_file(&entry.path());
    }
}

fn ensure_private_dir(dir: &Path) -> Result<(), GuestCredentialsError> {
    let previous = create_private_dir(dir).map_err(|source| GuestCredentialsError::CreateDir {
        path: dir.to_path_buf(),
        source,
    })?;
    if let PreviousAccess::Shared { mode } = previous {
        warn!(
            path = %dir.display(),
            previous_mode = format_args!("{mode:o}"),
            "other accounts had access to this guest credential directory, which is now restricted to its owner"
        );
    }
    Ok(())
}

fn remove_single_file(path: &Path) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        warn!(path = %path.display(), %err, "failed to remove guest credential file");
    }
}

fn hashed_filename(prefix: &str, raw_id: &str) -> String {
    let digest = Sha256::digest(raw_id.as_bytes());
    format!("{prefix}{digest:x}{FILE_SUFFIX}")
}
