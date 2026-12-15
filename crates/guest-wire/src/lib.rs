// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

pub const DEFAULT_HOST_RUNTIME_DIR: &str = "/run/isolated-vm-host";
pub const CLIPBOARD_CONFIG_FILE_NAME: &str = "beamshift-clipboard.json";
pub const CLIPBOARD_CONFIG_ENV_VAR: &str = "BEAMSHIFT_CLIPBOARD_CONFIG";
pub const CLIPBOARD_HOST_FILE_ENV_VAR: &str = "BEAMSHIFT_CLIPBOARD_HOST_FILE";
pub const MCP_CONFIG_FILE_NAME: &str = "beamshift-mcp.json";
pub const MCP_CONFIG_ENV_VAR: &str = "BEAMSHIFT_MCP_CONFIG";
pub const MCP_HOST_FILE_ENV_VAR: &str = "BEAMSHIFT_MCP_HOST_FILE";
pub const AGENTD_CONFIG_FILE_NAME: &str = "beamshift-agentd.json";
pub const AGENTD_HOST_FILE_ENV_VAR: &str = "BEAMSHIFT_AGENTD_HOST_FILE";

pub const CLIPBOARD_API_PREFIX: &str = "/api/clipboard";
pub const CLIPBOARD_TYPES_SUBPATH: &str = "/types";
pub const CLIPBOARD_PASTE_SUBPATH: &str = "/paste";
pub const CLIPBOARD_COPY_SUBPATH: &str = "/copy";
pub const CLIPBOARD_CLEAR_SUBPATH: &str = "/clear";

pub const VM_FILES_API_PREFIX: &str = "/api/vm-files";
pub const VM_FILES_POLL_SUBPATH: &str = "/poll";
pub const VM_FILES_STREAM_SUBPATH: &str = "/stream";
pub const VM_FILES_RECEIVE_SUBPATH: &str = "/receive";
pub const VM_FILES_DONE_SUBPATH: &str = "/done";
pub const VM_FILES_STAT_SUBPATH: &str = "/stat";
pub const VM_FILES_TELEMETRY_SUBPATH: &str = "/telemetry";

pub const MCP_API_PATH: &str = "/mcp";
pub const MCP_BOARD_EVENTS_API_PATH: &str = "/api/mcp/board-events";

pub const HEADER_VM_FILES_CAPABILITIES: &str = "x-beamshift-vm-files-capabilities";
pub const CAPABILITY_TELEMETRY: &str = "telemetry";

pub const HEADER_FILE_STATUS: &str = "x-beamshift-file-status";
pub const HEADER_FILE_SIZE: &str = "x-beamshift-file-size";
pub const HEADER_FILE_NAME: &str = "x-beamshift-file-name";
pub const HEADER_FILE_ETAG: &str = "x-beamshift-file-etag";
pub const HEADER_FILE_MTIME_SECS: &str = "x-beamshift-file-mtime-secs";
pub const HEADER_FILE_RANGE_START: &str = "x-beamshift-file-range-start";
pub const HEADER_FILE_RANGE_END: &str = "x-beamshift-file-range-end";
pub const HEADER_FILE_PATH: &str = "x-beamshift-file-path";

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardBridgeConfig {
    pub url: String,
    pub token: String,
}

impl fmt::Debug for ClipboardBridgeConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ClipboardBridgeConfig")
            .field("url", &self.url)
            .field("token", &format_args!("<redacted>"))
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpBridgeConfig {
    pub url: String,
    pub token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub events_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_enabled: Option<bool>,
}

impl fmt::Debug for McpBridgeConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("McpBridgeConfig")
            .field("url", &self.url)
            .field("events_url", &self.events_url)
            .field("notify_enabled", &self.notify_enabled)
            .field("token", &format_args!("<redacted>"))
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum VmFilePollCommand {
    Read {
        request_id: String,
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_bytes: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        head_only: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        range: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        if_range_etag: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        if_none_match: Option<String>,
    },
    Write {
        request_id: String,
        filename: String,
    },
    Stat {
        request_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        paths: Vec<String>,
    },
    Telemetry {
        request_id: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmFileStreamStatus {
    Ok,
    Partial,
    Head,
    NotModified,
    RangeNotSatisfiable,
    NotFound,
    NotFile,
    Forbidden,
    TooLarge,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnknownVmFileStreamStatus;

impl fmt::Display for UnknownVmFileStreamStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("unknown VM file stream status")
    }
}

impl std::error::Error for UnknownVmFileStreamStatus {}

impl VmFileStreamStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Partial => "partial",
            Self::Head => "head",
            Self::NotModified => "not_modified",
            Self::RangeNotSatisfiable => "range_not_satisfiable",
            Self::NotFound => "not_found",
            Self::NotFile => "not_file",
            Self::Forbidden => "forbidden",
            Self::TooLarge => "too_large",
            Self::Error => "error",
        }
    }
}

impl FromStr for VmFileStreamStatus {
    type Err = UnknownVmFileStreamStatus;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "ok" => Ok(Self::Ok),
            "partial" => Ok(Self::Partial),
            "head" => Ok(Self::Head),
            "not_modified" => Ok(Self::NotModified),
            "range_not_satisfiable" => Ok(Self::RangeNotSatisfiable),
            "not_found" => Ok(Self::NotFound),
            "not_file" => Ok(Self::NotFile),
            "forbidden" => Ok(Self::Forbidden),
            "too_large" => Ok(Self::TooLarge),
            "error" => Ok(Self::Error),
            _ => Err(UnknownVmFileStreamStatus),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmFileWriteStatus {
    Ok,
    NoSpace,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnknownVmFileWriteStatus;

impl fmt::Display for UnknownVmFileWriteStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("unknown VM file write status")
    }
}

impl std::error::Error for UnknownVmFileWriteStatus {}

impl VmFileWriteStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::NoSpace => "no_space",
            Self::Error => "error",
        }
    }
}

impl FromStr for VmFileWriteStatus {
    type Err = UnknownVmFileWriteStatus;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "ok" => Ok(Self::Ok),
            "no_space" => Ok(Self::NoSpace),
            "error" => Ok(Self::Error),
            _ => Err(UnknownVmFileWriteStatus),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmFileStatEntry {
    pub raw: String,
    pub resolved: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmTelemetryProcess {
    pub pid: u32,
    pub name: String,
    pub resident_bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmTelemetryReport {
    pub mem_total_bytes: Option<u64>,
    pub mem_available_bytes: Option<u64>,
    pub anon_bytes: Option<u64>,
    pub cache_bytes: Option<u64>,
    pub shmem_bytes: Option<u64>,
    pub tmpfs_bytes: Option<u64>,
    pub balloon_held_bytes: Option<u64>,
    pub mem_launched_bytes: Option<u64>,
    pub vm_available_bytes: Option<u64>,
    pub store_used_bytes: Option<u64>,
    pub store_total_bytes: Option<u64>,
    #[serde(default)]
    pub top_processes: Vec<VmTelemetryProcess>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoardChangesStatusWire {
    Bootstrap,
    UpToDate,
    ChangesAvailable,
    FilteredEmpty,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoardEventKindWire {
    TaskCreated,
    TaskUpdated,
    TaskStatusMoved,
    TaskDeleted,
    MilestoneCreated,
    MilestoneUpdated,
    MilestoneDeleted,
    CommentAdded,
    CommentDeleted,
    EvidenceAdded,
    EvidenceDeleted,
    RequestCreated,
    RequestAnswered,
    RequestClosed,
    RequestDeleted,
    DraftAttached,
    DraftDecided,
    DraftDeleted,
    RelationChanged,
    SnippetChanged,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoardActorKindWire {
    User,
    Agent,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoardTrackWire {
    Manual,
    Orchestrated,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardNotificationEvent {
    pub seq: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_task_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub milestone_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track: Option<BoardTrackWire>,
    pub kind: BoardEventKindWire,
    pub actor_kind: BoardActorKindWire,
    pub actor_label: String,
    pub summary: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardNotificationBatch {
    pub status: BoardChangesStatusWire,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_cursor: Option<i64>,
    pub next_cursor: i64,
    pub latest_cursor: i64,
    pub has_more: bool,
    pub events: Vec<BoardNotificationEvent>,
    pub formatted_markdown: String,
    pub summary: String,
}

#[cfg(test)]
mod tests;
