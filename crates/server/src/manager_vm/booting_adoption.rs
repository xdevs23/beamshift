// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use beamshift_core::ledger::ConversationId;
use beamshift_core::manager_session::VmId;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::private_files::{PreviousAccess, create_private_dir, write_private_file_atomic};

use super::{conversation_dir_name, parse_conversation_dir_id};

const BOOTING_RECORDS_DIR: &str = "manager-booting-vms";
const RECORD_FILE_SUFFIX: &str = ".json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct DetachedBootingRecordWire {
    conversation_id: i64,
    vm_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DetachedBootingEntry {
    pub(super) conv_id: ConversationId,
    pub(super) vm_id: Option<VmId>,
}

#[must_use]
pub(super) fn booting_records_root_for(data_dir: &Path) -> PathBuf {
    data_dir.join(BOOTING_RECORDS_DIR)
}

#[must_use]
pub(super) fn booting_record_path_for(data_dir: &Path, conv_id: ConversationId) -> PathBuf {
    booting_records_root_for(data_dir).join(format!(
        "{}{}",
        conversation_dir_name(conv_id),
        RECORD_FILE_SUFFIX
    ))
}

pub(super) fn write_detached_booting_record(
    data_dir: &Path,
    conv_id: ConversationId,
    vm_id: Option<&VmId>,
) -> io::Result<PathBuf> {
    let root = booting_records_root_for(data_dir);
    if let PreviousAccess::Shared { mode } = create_private_dir(&root)? {
        warn!(
            path = %root.display(),
            mode = format_args!("{mode:#o}"),
            "tightened permissions on detached booting VM records directory"
        );
    }
    let path = booting_record_path_for(data_dir, conv_id);
    let wire = DetachedBootingRecordWire {
        conversation_id: conv_id.as_i64(),
        vm_id: vm_id.map(|id| id.as_str().to_owned()),
    };
    let bytes = serde_json::to_vec(&wire).map_err(io::Error::other)?;
    write_private_file_atomic(&path, &bytes)?;
    Ok(path)
}

pub(super) fn remove_detached_booting_record(
    data_dir: &Path,
    conv_id: ConversationId,
) -> io::Result<()> {
    let path = booting_record_path_for(data_dir, conv_id);
    if let Err(err) = fs::remove_file(&path)
        && err.kind() != io::ErrorKind::NotFound
    {
        return Err(err);
    }
    prune_empty_dir(&booting_records_root_for(data_dir));
    Ok(())
}

pub(super) fn read_detached_booting_records_readonly(data_dir: &Path) -> Vec<DetachedBootingEntry> {
    let root = booting_records_root_for(data_dir);
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Vec::new(),
        Err(err) => {
            warn!(
                path = %root.display(),
                %err,
                "failed to read detached booting VM records directory"
            );
            return Vec::new();
        }
    };
    let mut parsed = Vec::new();
    for entry_result in entries {
        let entry = match entry_result {
            Ok(entry) => entry,
            Err(err) => {
                warn!(
                    path = %root.display(),
                    %err,
                    "failed to read detached booting VM record entry"
                );
                continue;
            }
        };
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        let Some(conv_id) = name_str
            .strip_suffix(RECORD_FILE_SUFFIX)
            .and_then(parse_conversation_dir_id)
        else {
            continue;
        };
        if let Some(record) = read_record(&entry.path(), conv_id) {
            parsed.push(record);
        }
    }
    parsed.sort_by_key(|entry| entry.conv_id);
    parsed
}

pub(super) fn scan_detached_booting_records(
    data_dir: &Path,
) -> io::Result<Vec<DetachedBootingEntry>> {
    let root = booting_records_root_for(data_dir);
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut parsed = Vec::new();
    for entry_result in entries {
        let entry = match entry_result {
            Ok(entry) => entry,
            Err(err) => {
                warn!(path = %root.display(), %err, "failed to read detached booting VM record entry");
                continue;
            }
        };
        let path = entry.path();
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            remove_corrupt_record(&path);
            continue;
        };
        let Some(conv_id) = name_str
            .strip_suffix(RECORD_FILE_SUFFIX)
            .and_then(parse_conversation_dir_id)
        else {
            remove_corrupt_record(&path);
            continue;
        };
        match read_record(&path, conv_id) {
            Some(record) => parsed.push(record),
            None => remove_corrupt_record(&path),
        }
    }
    parsed.sort_by_key(|entry| entry.conv_id);
    prune_empty_dir(&root);
    Ok(parsed)
}

fn read_record(path: &Path, expected_conv_id: ConversationId) -> Option<DetachedBootingEntry> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return None,
        Err(err) => {
            warn!(
                path = %path.display(),
                %err,
                "failed to inspect detached booting VM adoption record"
            );
            return None;
        }
    };
    if !meta.file_type().is_file() {
        return None;
    }
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return None,
        Err(err) => {
            warn!(
                path = %path.display(),
                %err,
                "failed to read detached booting VM adoption record"
            );
            return None;
        }
    };
    let wire: DetachedBootingRecordWire = match serde_json::from_slice(&bytes) {
        Ok(wire) => wire,
        Err(err) => {
            warn!(
                path = %path.display(),
                %err,
                "failed to parse detached booting VM adoption record"
            );
            return None;
        }
    };
    if wire.conversation_id != expected_conv_id.as_i64() {
        return None;
    }
    let vm_id = match wire.vm_id {
        Some(raw) => match VmId::parse(&raw) {
            Ok(vm_id) => Some(vm_id),
            Err(err) => {
                warn!(
                    path = %path.display(),
                    vm_id = %raw,
                    %err,
                    "ignoring invalid VM id in detached booting VM adoption record"
                );
                None
            }
        },
        None => None,
    };
    Some(DetachedBootingEntry {
        conv_id: expected_conv_id,
        vm_id,
    })
}

fn remove_corrupt_record(path: &Path) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        warn!(
            path = %path.display(),
            %err,
            "failed to remove corrupt detached booting VM record"
        );
    }
}

fn prune_empty_dir(path: &Path) {
    if let Err(err) = fs::remove_dir(path)
        && !matches!(
            err.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
        )
    {
        warn!(
            path = %path.display(),
            %err,
            "failed to prune empty detached booting VM records directory"
        );
    }
}
