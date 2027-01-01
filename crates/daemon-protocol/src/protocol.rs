// SPDX-License-Identifier: AGPL-3.0-only

mod capabilities;
mod conversions;
mod host_commands;
#[cfg(test)]
mod tests;
mod wire_compat;
mod wire_enum;

use std::error::Error;
use std::fmt;
use std::path::PathBuf;

use beamshift_contracts::{ClipboardOp, HarnessId, TermServerMessage};
use serde::{Deserialize, Serialize};

pub use capabilities::{DaemonCapabilities, DaemonCapability};
pub use wire_compat::resolve_open_tab_host_files;
pub(crate) use wire_compat::{encode_open_tab_host_files, encode_open_tab_launch_spec};
use wire_enum::define_wire_enum;

pub const LEGACY_WIRE_COMPAT_VERSION: u32 = 5;
pub const INPUT_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonReady {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<u32>,
    pub daemon_pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Vec<DaemonCapability>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_hash: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostFileWire {
    pub env_var: String,
    pub path: PathBuf,
}

define_wire_enum! {
    pub enum ClientHello {
        Rpc(RpcRequest),
        SubscribeTab {
            tab_id: String,
        },
        AttachServer {
            #[wire(default, skip_if = Option::is_none)]
            protocol_version: Option<u32>,
            server_id: String,
            toolchain: VmToolchainWire,
        },
    }
    unknown = named;
}

define_wire_enum! {
    pub enum RpcRequest {
        Ping,
        ListTabs {
            #[wire(default)]
            project_id: Option<String>,
        },
        GetTab {
            tab_id: String,
        },
        OpenTab {
            tab_id: String,
            spec: Box<LaunchSpecWire>,
            cols: u16,
            rows: u16,
            #[wire(default, skip_if = Vec::is_empty)]
            host_files: Vec<HostFileWire>,
            #[wire(default, skip_if = Option::is_none)]
            clipboard_host_file: Option<PathBuf>,
            #[wire(default, skip_if = Option::is_none)]
            mcp_host_file: Option<PathBuf>,
            #[wire(default, skip_if = Option::is_none)]
            agentd_host_file: Option<PathBuf>,
            toolchain: Box<VmToolchainWire>,
        },
        CloseTab {
            tab_id: String,
        },
        WriteInput {
            tab_id: String,
            bytes: Vec<u8>,
        },
        Resize {
            tab_id: String,
            cols: u16,
            rows: u16,
        },
        Scroll {
            tab_id: String,
            delta_lines: i32,
        },
        StopVm {
            vm_id: String,
            #[wire(default)]
            manager_bin: Option<PathBuf>,
        },
        SendClipboardRequest {
            tab_id: String,
            request_id: String,
            op: ClipboardOp,
        },
        ResolveHostCommand {
            id: String,
            decision: HostCommandDecisionWire,
        },
        StopIfIdle,
    }
    unknown = named;
}

define_wire_enum! {
    pub enum RpcResponse {
        Pong {
            #[wire(default, skip_if = Option::is_none)]
            protocol_version: Option<u32>,
            daemon_pid: u32,
            #[wire(default, skip_if = Option::is_none)]
            capabilities: Option<Vec<DaemonCapability>>,
            #[wire(default, skip_if = Option::is_none)]
            build_hash: Option<String>,
        },
        Tabs(Vec<TabMetaWire>),
        Tab(Option<TabMetaWire>),
        OpenedTab(TabMetaWire),
        Closed(bool),
        Unit,
        Delivered(usize),
        Resolved(bool),
        StopIfIdle {
            stopped: bool,
            active_sessions: usize,
        },
        Failed(DaemonErrorWire),
    }
    unknown = named;
}

define_wire_enum! {
    pub enum SubscribeTabInit {
        Ready {
            snapshot: TermServerMessage,
        },
        NotFound,
        Error(DaemonErrorWire),
    }
    unknown = named;
}

define_wire_enum! {
    pub enum TabStreamOutbound {
        Term(TermServerMessage),
        ClipboardCopy {
            text: String,
        },
    }
    unknown = unit;
}

define_wire_enum! {
    pub enum TabStreamInbound {
        Input {
            bytes: Vec<u8>,
        },
        Resize {
            cols: u16,
            rows: u16,
        },
        Scroll {
            delta: i32,
        },
        FetchHistoryLines {
            start_line: u64,
            end_line: u64,
        },
    }
    unknown = unit;
}

define_wire_enum! {
    pub enum ServerEvent {
        Welcome {
            #[wire(default, skip_if = Option::is_none)]
            protocol_version: Option<u32>,
            daemon_pid: u32,
            #[wire(default, skip_if = Option::is_none)]
            capabilities: Option<Vec<DaemonCapability>>,
            #[wire(default, skip_if = Option::is_none)]
            build_hash: Option<String>,
            #[wire(default)]
            live_tabs: Vec<TabMetaWire>,
            #[wire(default)]
            background_boots: Vec<TabMetaWire>,
            #[wire(default)]
            pending_host_commands: Vec<HostCommandRequestWire>,
        },
        ProtocolMismatch {
            daemon_protocol_version: u32,
            daemon_pid: u32,
        },
        Replaced,
        TabsChanged,
        TabVmBound {
            tab_id: String,
            vm_id: String,
        },
        TabReleased {
            tab_id: String,
            #[wire(default, skip_if = Option::is_none)]
            owner: Option<TabOwnerWire>,
        },
        TabClosed {
            tab_id: String,
            owner: TabOwnerWire,
        },
        TabExited {
            meta: Box<TabMetaWire>,
        },
        HostCommandPending(Box<HostCommandRequestWire>),
        HostCommandCancelled {
            id: String,
        },
    }
    unknown = unit;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostCommandRequestWire {
    pub id: String,
    pub vm_id: String,
    pub project: String,
    pub cwd: String,
    pub description: String,
    pub reason: String,
    pub command: String,
    pub detached: bool,
    pub prompt: Option<HostPromptWire>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostPromptWire {
    pub kind: HostPromptKindWire,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostPromptKindWire {
    Input,
    Notification,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostCommandDecisionWire {
    Approve,
    Deny { reason: String },
    Answer { answer: String },
    Acknowledge,
}

impl fmt::Debug for HostCommandDecisionWire {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Approve => formatter.write_str("Approve"),
            Self::Deny { reason } => formatter
                .debug_struct("Deny")
                .field("reason", reason)
                .finish(),
            Self::Answer { .. } => formatter
                .debug_struct("Answer")
                .field("answer", &format_args!("<redacted>"))
                .finish(),
            Self::Acknowledge => formatter.write_str("Acknowledge"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabMetaWire {
    pub id: String,
    pub owner: TabOwnerWire,
    pub kind: TabKindWire,
    pub label: String,
    pub entrypoint: Option<String>,
    pub vm_id: Option<String>,
    pub workdir: Option<String>,
    pub title: Option<String>,
    pub state: TabStateWire,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TabOwnerWire {
    Project { project_id: String },
    Scratch { name: String, dir: PathBuf },
    HostLogin { harness: HarnessId },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TabKindWire {
    Vm,
    Local,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TabStateWire {
    Booting,
    Running,
    Exited { code: i32 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LaunchSpecWire {
    LaunchVm {
        owner: TabOwnerWire,
        workdir: String,
        git_repo_dir: Option<PathBuf>,
        entrypoint: Option<String>,
        label: String,
    },
    AttachVm {
        owner: TabOwnerWire,
        vm_id: String,
        label: String,
    },
    LocalShell {
        project_id: String,
        project_path: String,
        label: String,
    },
    HostCommand {
        owner: TabOwnerWire,
        program: PathBuf,
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        env: Vec<(String, String)>,
        workdir: String,
        label: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmToolchainWire {
    pub agentic_vm_flake: Option<String>,
    pub vm_flake_attr: Option<String>,
    pub launcher_bin: Option<PathBuf>,
    pub attach_bin: Option<PathBuf>,
    pub manager_bin: Option<PathBuf>,
    pub nix_bin: PathBuf,
}

impl VmToolchainWire {
    #[must_use]
    pub const fn has_flake_override(&self) -> bool {
        self.agentic_vm_flake.is_some() || self.vm_flake_attr.is_some()
    }
}

define_wire_enum! {
    pub enum InvalidHostFileReasonWire {
        InvalidEnvVarName,
        DuplicateEnvVar,
        EmptyPath,
        PathContainsNul,
    }
    unknown = unit;
}

define_wire_enum! {
    pub enum DaemonErrorWire {
        ToolchainNotConfigured {
            message: String,
        },
        TabNotFound {
            tab_id: String,
        },
        DuplicateTabId {
            tab_id: String,
        },
        OpenCancelled {
            tab_id: String,
        },
        ShuttingDown,
        CommandFailed {
            message: String,
        },
        InvalidTerminalSize {
            cols: u16,
            rows: u16,
        },
        InvalidHostFile {
            env_var: String,
            reason: InvalidHostFileReasonWire,
        },
        TerminalFailed {
            message: String,
        },
        TaskFailed {
            message: String,
        },
        Unsupported {
            operation: String,
        },
    }
    unknown = named;
}

impl fmt::Display for DaemonErrorWire {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ToolchainNotConfigured { message }
            | Self::CommandFailed { message }
            | Self::TerminalFailed { message } => formatter.write_str(message),
            Self::TabNotFound { tab_id } => write!(formatter, "terminal tab not found: {tab_id}"),
            Self::DuplicateTabId { tab_id } => {
                write!(formatter, "terminal tab already exists: {tab_id}")
            }
            Self::OpenCancelled { tab_id } => {
                write!(formatter, "terminal tab was closed while opening: {tab_id}")
            }
            Self::ShuttingDown => formatter.write_str("terminal daemon is shutting down"),
            Self::InvalidTerminalSize { cols, rows } => {
                write!(formatter, "invalid terminal size {cols}x{rows}")
            }
            Self::InvalidHostFile { env_var, reason } => match reason {
                InvalidHostFileReasonWire::InvalidEnvVarName => write!(
                    formatter,
                    "host file environment variable {env_var:?} must match BEAMSHIFT_<NAME>_HOST_FILE"
                ),
                InvalidHostFileReasonWire::DuplicateEnvVar => write!(
                    formatter,
                    "duplicate host file environment variable {env_var:?}"
                ),
                InvalidHostFileReasonWire::EmptyPath => write!(
                    formatter,
                    "host file path for {env_var:?} must not be empty"
                ),
                InvalidHostFileReasonWire::PathContainsNul => write!(
                    formatter,
                    "host file path for {env_var:?} must not contain NUL"
                ),
                InvalidHostFileReasonWire::Unknown => {
                    write!(formatter, "invalid host file for {env_var:?}")
                }
            },
            Self::TaskFailed { message } => write!(formatter, "terminal task failed: {message}"),
            Self::Unsupported { operation } => {
                write!(formatter, "terminal daemon does not support {operation}")
            }
            Self::Unknown { variant } => write!(
                formatter,
                "terminal daemon returned an unrecognized error ({variant})"
            ),
        }
    }
}

impl Error for DaemonErrorWire {}
