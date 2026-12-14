// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use tracing::warn;

use crate::private_files::{PreviousAccess, create_private_dir, write_private_file_atomic};

use super::{CredentialOwner, GuestCredentialsError, GuestService, SweepScope};

const TAB_PREFIX: &str = "tab-";
const VM_PREFIX: &str = "vm-";
const CONVERSATION_PREFIX: &str = "conv-";
const LEGACY_MANAGER_PREFIX: &str = "manager-";
const DISCOVERY_PREFIX: &str = "discover-";
const FILE_SUFFIX: &str = ".json";

pub(super) fn service_dir(root_dir: &Path, service: GuestService) -> PathBuf {
    root_dir.join(service.dir_name())
}

pub(super) fn legacy_service_dir(root_dir: &Path, service: GuestService) -> Option<PathBuf> {
    root_dir
        .parent()
        .map(|data_dir| data_dir.join(service.legacy_dir_name()))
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

pub(super) fn legacy_owner_file_name(
    service: GuestService,
    owner: &CredentialOwner,
) -> Option<String> {
    match (service, owner) {
        (GuestService::Clipboard | GuestService::Mcp, CredentialOwner::Tab(tab_id)) => {
            is_safe_filename_segment(tab_id.as_str())
                .then(|| format!("{TAB_PREFIX}{}{FILE_SUFFIX}", tab_id.as_str()))
        }
        (GuestService::Mcp, CredentialOwner::ManagerConversation(conv_id)) => Some(format!(
            "{LEGACY_MANAGER_PREFIX}{}{FILE_SUFFIX}",
            conv_id.as_i64()
        )),
        (GuestService::Agentd, _) => Some(owner_file_name(owner)),
        _ => None,
    }
}

pub(super) fn legacy_owner_host_file_path(
    root_dir: &Path,
    service: GuestService,
    owner: &CredentialOwner,
) -> Option<PathBuf> {
    let dir = legacy_service_dir(root_dir, service)?;
    let file_name = legacy_owner_file_name(service, owner)?;
    Some(dir.join(file_name))
}

pub(super) fn matches_sweep_scope(file_name: &OsStr, scope: SweepScope) -> bool {
    let Some(name) = file_name.to_str() else {
        return false;
    };
    let Some(stem) = name.strip_suffix(FILE_SUFFIX) else {
        return false;
    };
    let rest = match scope {
        SweepScope::All => stem
            .strip_prefix(TAB_PREFIX)
            .or_else(|| stem.strip_prefix(VM_PREFIX))
            .or_else(|| stem.strip_prefix(CONVERSATION_PREFIX))
            .or_else(|| stem.strip_prefix(LEGACY_MANAGER_PREFIX))
            .or_else(|| stem.strip_prefix(DISCOVERY_PREFIX)),
        SweepScope::ManagerOnly => stem
            .strip_prefix(CONVERSATION_PREFIX)
            .or_else(|| stem.strip_prefix(LEGACY_MANAGER_PREFIX)),
    };
    rest.is_some_and(|suffix| !suffix.is_empty())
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

pub(super) fn sweep_untracked_files(
    dir: &Path,
    kept_filenames: &HashSet<OsString>,
    scope: SweepScope,
) {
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
        if !matches_sweep_scope(&file_name, scope) || kept_filenames.contains(&file_name) {
            continue;
        }
        remove_single_file(&entry.path());
    }
}

pub(super) fn remove_dir_if_empty(dir: &Path) {
    if let Err(err) = fs::remove_dir(dir)
        && err.kind() != io::ErrorKind::NotFound
        && err.kind() != io::ErrorKind::DirectoryNotEmpty
    {
        warn!(
            path = %dir.display(),
            %err,
            "failed to remove empty legacy guest credential directory"
        );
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

fn is_safe_filename_segment(raw: &str) -> bool {
    !raw.is_empty() && !raw.contains(['/', '\\', '\0']) && raw != "." && raw != ".."
}
