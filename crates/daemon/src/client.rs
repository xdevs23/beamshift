// SPDX-License-Identifier: AGPL-3.0-only

mod attachment;
mod error;
mod spawn;
mod tab_stream;

use std::env;
use std::path::PathBuf;
use std::time::Duration;

use beamshift_contracts::ClipboardOp;
use beamshift_core::host_command::{HostCommandDecision, HostCommandId};
use beamshift_core::project::ProjectId;
use beamshift_core::terminal::{LaunchSpec, TabId, TabMeta, TerminalSize};
use beamshift_pty::VmToolchain;
use tokio::net::UnixStream;
use tokio::time::timeout;

pub use attachment::{AttachmentUpdate, DaemonEvent, ServerAttachment, ServerEventStream};
pub use error::{DaemonClientError, DaemonExchangeStage};
pub use tab_stream::{TabStreamReader, TabStreamWriter, TabSubscription};

use crate::frame::{FrameError, FrameReader, FrameWriter};
use crate::protocol::{
    ClientHello, DAEMON_PROTOCOL_VERSION, INPUT_CHUNK_BYTES, RpcRequest, RpcResponse,
    SubscribeTabInit, VmToolchainWire,
};
use crate::run_dir::RunDirectory;

const DAEMON_BINARY_NAME: &str = env!("CARGO_PKG_NAME");
const QUICK_EXCHANGE_LIMIT: Duration = Duration::from_secs(5);
const EXTERNAL_TOOL_REPLY_LIMIT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Default)]
pub struct TabHostFiles {
    pub clipboard: Option<PathBuf>,
    pub mcp: Option<PathBuf>,
    pub agentd: Option<PathBuf>,
}

pub struct DaemonClient {
    data_dir: PathBuf,
    run_dir: RunDirectory,
    daemon_bin: PathBuf,
    toolchain: VmToolchainWire,
}

impl DaemonClient {
    /// # Errors
    /// Returns [`DaemonClientError`] if no daemon answers and a new one cannot be started.
    pub async fn connect_or_spawn(
        data_dir: PathBuf,
        daemon_bin: PathBuf,
        toolchain: VmToolchain,
    ) -> Result<Self, DaemonClientError> {
        let client = Self {
            run_dir: RunDirectory::new(&data_dir),
            data_dir,
            daemon_bin,
            toolchain: toolchain.into(),
        };
        client.ensure_running().await?;
        Ok(client)
    }

    /// # Errors
    /// Returns [`DaemonClientError`] if no daemon answers and a new one cannot be started.
    pub async fn ensure_running(&self) -> Result<(), DaemonClientError> {
        match self.ping().await {
            Err(err) if err.is_daemon_absent() => spawn::start_daemon(self).await,
            outcome => outcome,
        }
    }

    /// # Errors
    /// Returns [`DaemonClientError`] if the daemon cannot be reached or refuses the request.
    pub async fn is_ready(&self) -> Result<bool, DaemonClientError> {
        match self.ping().await {
            Ok(()) => Ok(true),
            Err(err) if err.is_daemon_absent() => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// # Errors
    /// Returns [`DaemonClientError`] if the daemon cannot be reached or refuses the request.
    pub async fn list_tabs(
        &self,
        project_id: Option<&ProjectId>,
    ) -> Result<Vec<TabMeta>, DaemonClientError> {
        let request = RpcRequest::ListTabs {
            project_id: project_id.map(|id| id.as_str().to_owned()),
        };
        match self.call(request).await? {
            RpcResponse::Tabs(tabs) => Ok(tabs.into_iter().map(TabMeta::from).collect()),
            other => Err(unexpected_reply(other)),
        }
    }

    /// # Errors
    /// Returns [`DaemonClientError`] if the daemon cannot be reached or refuses the request.
    pub async fn get_tab(&self, tab_id: &TabId) -> Result<Option<TabMeta>, DaemonClientError> {
        let request = RpcRequest::GetTab {
            tab_id: tab_id.as_str().to_owned(),
        };
        match self.call(request).await? {
            RpcResponse::Tab(tab) => Ok(tab.map(TabMeta::from)),
            other => Err(unexpected_reply(other)),
        }
    }

    /// # Errors
    /// Returns [`DaemonClientError`] if the daemon cannot be reached or refuses the request.
    pub async fn open_tab(
        &self,
        tab_id: TabId,
        spec: LaunchSpec,
        size: TerminalSize,
        host_files: TabHostFiles,
    ) -> Result<TabMeta, DaemonClientError> {
        let request = RpcRequest::OpenTab {
            tab_id: tab_id.into_inner(),
            spec: Box::new(spec.into()),
            cols: size.cols(),
            rows: size.rows(),
            clipboard_host_file: host_files.clipboard,
            mcp_host_file: host_files.mcp,
            agentd_host_file: host_files.agentd,
            toolchain: Box::new(self.toolchain.clone()),
        };
        match self.call(request).await? {
            RpcResponse::OpenedTab(tab) => Ok(tab.into()),
            other => Err(unexpected_reply(other)),
        }
    }

    /// # Errors
    /// Returns [`DaemonClientError`] if the daemon cannot be reached or refuses the request.
    pub async fn close_tab(&self, tab_id: &TabId) -> Result<bool, DaemonClientError> {
        let request = RpcRequest::CloseTab {
            tab_id: tab_id.as_str().to_owned(),
        };
        match self.call(request).await? {
            RpcResponse::Closed(closed) => Ok(closed),
            other => Err(unexpected_reply(other)),
        }
    }

    /// # Errors
    /// Returns [`DaemonClientError`] if the daemon cannot be reached or refuses the request.
    pub async fn write_input(&self, tab_id: &TabId, bytes: &[u8]) -> Result<(), DaemonClientError> {
        for chunk in bytes.chunks(INPUT_CHUNK_BYTES) {
            self.call_for_unit(RpcRequest::WriteInput {
                tab_id: tab_id.as_str().to_owned(),
                bytes: chunk.to_vec(),
            })
            .await?;
        }
        Ok(())
    }

    /// # Errors
    /// Returns [`DaemonClientError`] if the daemon cannot be reached or refuses the request.
    pub async fn resize(
        &self,
        tab_id: &TabId,
        size: TerminalSize,
    ) -> Result<(), DaemonClientError> {
        self.call_for_unit(RpcRequest::Resize {
            tab_id: tab_id.as_str().to_owned(),
            cols: size.cols(),
            rows: size.rows(),
        })
        .await
    }

    /// # Errors
    /// Returns [`DaemonClientError`] if the daemon cannot be reached or refuses the request.
    pub async fn scroll(&self, tab_id: &TabId, delta_lines: i32) -> Result<(), DaemonClientError> {
        self.call_for_unit(RpcRequest::Scroll {
            tab_id: tab_id.as_str().to_owned(),
            delta_lines,
        })
        .await
    }

    /// # Errors
    /// Returns [`DaemonClientError`] if the daemon cannot be reached or refuses the request.
    pub async fn stop_vm(&self, vm_id: &str) -> Result<(), DaemonClientError> {
        self.call_for_unit(RpcRequest::StopVm {
            vm_id: vm_id.to_owned(),
            manager_bin: self.toolchain.manager_bin.clone(),
        })
        .await
    }

    /// # Errors
    /// Returns [`DaemonClientError`] if the daemon cannot be reached or refuses the request.
    pub async fn send_clipboard_request(
        &self,
        tab_id: &TabId,
        request_id: String,
        op: ClipboardOp,
    ) -> Result<usize, DaemonClientError> {
        let request = RpcRequest::SendClipboardRequest {
            tab_id: tab_id.as_str().to_owned(),
            request_id,
            op,
        };
        match self.call(request).await? {
            RpcResponse::Delivered(browsers) => Ok(browsers),
            other => Err(unexpected_reply(other)),
        }
    }

    /// # Errors
    /// Returns [`DaemonClientError`] if the daemon cannot be reached or refuses the request.
    pub async fn resolve_host_command(
        &self,
        id: &HostCommandId,
        decision: HostCommandDecision,
    ) -> Result<bool, DaemonClientError> {
        let request = RpcRequest::ResolveHostCommand {
            id: id.as_str().to_owned(),
            decision: decision.into(),
        };
        match self.call(request).await? {
            RpcResponse::Resolved(resolved) => Ok(resolved),
            other => Err(unexpected_reply(other)),
        }
    }

    /// # Errors
    /// Returns [`DaemonClientError`] if the daemon cannot be reached or refuses the request.
    pub async fn subscribe_tab(
        &self,
        tab_id: &TabId,
    ) -> Result<Option<TabSubscription>, DaemonClientError> {
        let stream = self
            .open_connection(&ClientHello::SubscribeTab {
                tab_id: tab_id.as_str().to_owned(),
            })
            .await?;
        let (read_half, write_half) = stream.into_split();
        let mut reader = FrameReader::new(read_half);
        match await_reply(QUICK_EXCHANGE_LIMIT, reader.read::<SubscribeTabInit>()).await? {
            Some(SubscribeTabInit::Ready { snapshot }) => Ok(Some(TabSubscription {
                snapshot,
                reader: TabStreamReader::new(reader),
                writer: TabStreamWriter::new(FrameWriter::new(write_half)),
            })),
            Some(SubscribeTabInit::NotFound) => Ok(None),
            Some(SubscribeTabInit::Error(error)) => Err(DaemonClientError::Daemon(error)),
            None => Err(DaemonClientError::ClosedWithoutReply),
        }
    }

    /// # Errors
    /// Returns [`DaemonClientError`] if the daemon cannot be reached or refuses the request.
    pub async fn attach_server(
        &self,
        server_id: &str,
    ) -> Result<ServerAttachment, DaemonClientError> {
        let stream = self
            .open_connection(&ClientHello::AttachServer {
                protocol_version: DAEMON_PROTOCOL_VERSION,
                server_id: server_id.to_owned(),
                toolchain: self.toolchain.clone(),
            })
            .await?;
        within(
            DaemonExchangeStage::AwaitReply,
            QUICK_EXCHANGE_LIMIT,
            ServerAttachment::accept_welcome(FrameReader::new(stream)),
        )
        .await
    }

    async fn ping(&self) -> Result<(), DaemonClientError> {
        match self.call(RpcRequest::Ping).await? {
            RpcResponse::Pong {
                protocol_version: DAEMON_PROTOCOL_VERSION,
                ..
            } => Ok(()),
            RpcResponse::Pong {
                protocol_version,
                daemon_pid,
            } => Err(DaemonClientError::ProtocolMismatch {
                daemon_protocol_version: protocol_version,
                daemon_pid,
            }),
            other => Err(unexpected_reply(other)),
        }
    }

    async fn call_for_unit(&self, request: RpcRequest) -> Result<(), DaemonClientError> {
        match self.call(request).await? {
            RpcResponse::Unit => Ok(()),
            other => Err(unexpected_reply(other)),
        }
    }

    async fn call(&self, request: RpcRequest) -> Result<RpcResponse, DaemonClientError> {
        let limit = reply_limit(&request);
        let stream = self.open_connection(&ClientHello::Rpc(request)).await?;
        match await_reply(limit, FrameReader::new(stream).read::<RpcResponse>()).await? {
            Some(RpcResponse::Failed(error)) => Err(DaemonClientError::Daemon(error)),
            Some(response) => Ok(response),
            None => Err(DaemonClientError::ClosedWithoutReply),
        }
    }

    async fn open_connection(&self, hello: &ClientHello) -> Result<UnixStream, DaemonClientError> {
        let socket_path = self.run_dir.socket_path();
        let connecting = async {
            UnixStream::connect(&socket_path)
                .await
                .map_err(|source| DaemonClientError::Connect {
                    path: socket_path.clone(),
                    source,
                })
        };
        let mut stream = within(
            DaemonExchangeStage::Connect,
            QUICK_EXCHANGE_LIMIT,
            connecting,
        )
        .await?;
        let sending = async {
            FrameWriter::new(&mut stream)
                .write(hello)
                .await
                .map_err(DaemonClientError::exchange)
        };
        within(
            DaemonExchangeStage::SendRequest,
            QUICK_EXCHANGE_LIMIT,
            sending,
        )
        .await?;
        Ok(stream)
    }
}

#[must_use]
pub fn resolve_daemon_bin(explicit: Option<PathBuf>) -> PathBuf {
    explicit
        .or_else(sibling_daemon_bin)
        .unwrap_or_else(|| PathBuf::from(DAEMON_BINARY_NAME))
}

fn sibling_daemon_bin() -> Option<PathBuf> {
    let current_exe = env::current_exe().ok()?;
    let sibling = current_exe.parent()?.join(DAEMON_BINARY_NAME);
    sibling.is_file().then_some(sibling)
}

fn reply_limit(request: &RpcRequest) -> Duration {
    match request {
        RpcRequest::OpenTab { .. } | RpcRequest::StopVm { .. } => EXTERNAL_TOOL_REPLY_LIMIT,
        RpcRequest::Ping
        | RpcRequest::ListTabs { .. }
        | RpcRequest::GetTab { .. }
        | RpcRequest::CloseTab { .. }
        | RpcRequest::WriteInput { .. }
        | RpcRequest::Resize { .. }
        | RpcRequest::Scroll { .. }
        | RpcRequest::SendClipboardRequest { .. }
        | RpcRequest::ResolveHostCommand { .. } => QUICK_EXCHANGE_LIMIT,
    }
}

async fn await_reply<T>(
    limit: Duration,
    reading: impl Future<Output = Result<T, FrameError>>,
) -> Result<T, DaemonClientError> {
    within(DaemonExchangeStage::AwaitReply, limit, async {
        reading.await.map_err(DaemonClientError::exchange)
    })
    .await
}

async fn within<T>(
    stage: DaemonExchangeStage,
    limit: Duration,
    work: impl Future<Output = Result<T, DaemonClientError>>,
) -> Result<T, DaemonClientError> {
    timeout(limit, work)
        .await
        .map_err(|_| DaemonClientError::TimedOut { stage, limit })?
}

fn unexpected_reply(reply: RpcResponse) -> DaemonClientError {
    DaemonClientError::UnexpectedReply {
        reply: Box::new(reply),
    }
}
