// SPDX-License-Identifier: AGPL-3.0-only

mod attachment;
mod error;
mod spawn;
mod tab_stream;

use std::borrow::Borrow;
use std::env;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use beamshift_actor::lock_unpoison;
use beamshift_contracts::{
    ClipboardOp, ComponentUpdateDecision, compare_component_hash, normalize_component_hash,
};
use beamshift_core::host_command::{HostCommandDecision, HostCommandId};
use beamshift_core::project::ProjectId;
use beamshift_core::terminal::{LaunchSpec, TabId, TabMeta, TerminalSize};
use tokio::net::UnixStream;
use tokio::time::timeout;
use tracing::debug;

pub use attachment::{AttachmentUpdate, DaemonEvent, ServerAttachment, ServerEventStream};
pub use error::{DaemonClientError, DaemonExchangeStage};
pub use tab_stream::{TabStreamMessage, TabStreamReader, TabStreamWriter, TabSubscription};

use crate::frame::{FrameError, FrameReader, FrameWriter};
use crate::protocol::{
    ClientHello, DaemonCapabilities, DaemonCapability, HostFileWire, INPUT_CHUNK_BYTES,
    LEGACY_WIRE_COMPAT_VERSION, RpcRequest, RpcResponse, SubscribeTabInit, VmToolchainWire,
    encode_open_tab_host_files, encode_open_tab_launch_spec,
};
use crate::run_dir::RunDirectory;

pub const INTERNAL_DAEMON_ARG: &str = "--internal-daemon";
const DAEMON_BINARY_NAME: &str = "beamshift-daemon";
const QUICK_EXCHANGE_LIMIT: Duration = Duration::from_secs(5);
const EXTERNAL_TOOL_REPLY_LIMIT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonCommand {
    pub program: PathBuf,
    pub args: Vec<OsString>,
}

impl DaemonCommand {
    #[must_use]
    pub const fn with_args(program: PathBuf, args: Vec<OsString>) -> Self {
        Self { program, args }
    }
}

impl From<PathBuf> for DaemonCommand {
    fn from(program: PathBuf) -> Self {
        Self {
            program,
            args: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonStopOutcome {
    Stopped,
    Busy { active_sessions: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectedDaemonPeer {
    pub reported_pid: u32,
    pub socket_peer_pid: Option<u32>,
    pub socket_peer_uid: u32,
}

pub struct DaemonClient {
    data_dir: PathBuf,
    run_dir: RunDirectory,
    daemon_cmd: DaemonCommand,
    toolchain: VmToolchainWire,
    capabilities: Mutex<DaemonCapabilities>,
    daemon_build_hash: Mutex<Option<String>>,
    daemon_pid: Mutex<Option<u32>>,
}

impl DaemonClient {
    pub async fn connect_or_spawn(
        data_dir: PathBuf,
        daemon_cmd: impl Into<DaemonCommand>,
        toolchain: VmToolchainWire,
    ) -> Result<Self, DaemonClientError> {
        let client = Self {
            run_dir: RunDirectory::new(&data_dir),
            data_dir,
            daemon_cmd: daemon_cmd.into(),
            toolchain,
            capabilities: Mutex::new(DaemonCapabilities::legacy_baseline()),
            daemon_build_hash: Mutex::new(None),
            daemon_pid: Mutex::new(None),
        };
        client.ensure_running().await?;
        Ok(client)
    }

    #[must_use]
    pub fn capabilities(&self) -> DaemonCapabilities {
        lock_unpoison(&self.capabilities).clone()
    }

    #[must_use]
    pub fn daemon_build_hash(&self) -> Option<String> {
        lock_unpoison(&self.daemon_build_hash).clone()
    }

    #[must_use]
    pub fn daemon_pid(&self) -> Option<u32> {
        *lock_unpoison(&self.daemon_pid)
    }

    #[must_use]
    pub const fn run_dir(&self) -> &RunDirectory {
        &self.run_dir
    }

    #[must_use]
    pub const fn toolchain(&self) -> &VmToolchainWire {
        &self.toolchain
    }

    #[must_use]
    pub fn compare_daemon_build_hash(
        &self,
        expected_daemon_hash: Option<&str>,
    ) -> ComponentUpdateDecision {
        let running = self.daemon_build_hash();
        compare_component_hash(running.as_deref(), expected_daemon_hash)
    }

    #[must_use]
    pub fn supports(&self, cap: impl Borrow<DaemonCapability>) -> bool {
        lock_unpoison(&self.capabilities).supports(cap.borrow())
    }

    pub(super) fn record_capabilities(&self, capabilities: DaemonCapabilities) {
        *lock_unpoison(&self.capabilities) = capabilities;
    }

    pub(super) fn record_build_hash(&self, build_hash: Option<&str>) {
        let normalized = normalize_component_hash(build_hash).map(ToOwned::to_owned);
        *lock_unpoison(&self.daemon_build_hash) = normalized;
    }

    pub(super) fn record_daemon_pid(&self, pid: u32) {
        *lock_unpoison(&self.daemon_pid) = Some(pid);
    }

    fn require_capability(&self, cap: DaemonCapability) -> Result<(), DaemonClientError> {
        if self.supports(&cap) {
            Ok(())
        } else {
            Err(DaemonClientError::UnsupportedCapability(cap))
        }
    }

    pub async fn ensure_running(&self) -> Result<(), DaemonClientError> {
        match self.ping().await {
            Err(err) if err.is_daemon_absent() => spawn::start_daemon(self).await,
            outcome => outcome,
        }
    }

    pub async fn is_ready(&self) -> Result<bool, DaemonClientError> {
        match self.ping().await {
            Ok(()) => Ok(true),
            Err(err) if err.is_daemon_absent() => Ok(false),
            Err(err) => Err(err),
        }
    }

    pub async fn list_tabs(
        &self,
        project_id: Option<&ProjectId>,
    ) -> Result<Vec<TabMeta>, DaemonClientError> {
        self.require_capability(DaemonCapability::Tabs)?;
        let request = RpcRequest::ListTabs {
            project_id: project_id.map(|id| id.as_str().to_owned()),
        };
        match self.call(request).await? {
            RpcResponse::Tabs(tabs) => Ok(tabs.into_iter().map(TabMeta::from).collect()),
            other => Err(unexpected_reply(other)),
        }
    }

    pub async fn get_tab(&self, tab_id: &TabId) -> Result<Option<TabMeta>, DaemonClientError> {
        self.require_capability(DaemonCapability::Tabs)?;
        let request = RpcRequest::GetTab {
            tab_id: tab_id.as_str().to_owned(),
        };
        match self.call(request).await? {
            RpcResponse::Tab(tab) => Ok(tab.map(TabMeta::from)),
            other => Err(unexpected_reply(other)),
        }
    }

    pub async fn open_tab(
        &self,
        tab_id: TabId,
        spec: LaunchSpec,
        size: TerminalSize,
        host_files: Vec<HostFileWire>,
    ) -> Result<TabMeta, DaemonClientError> {
        self.require_capability(DaemonCapability::Tabs)?;
        if matches!(
            spec,
            LaunchSpec::LaunchVm { .. } | LaunchSpec::AttachVm { .. }
        ) {
            self.require_capability(DaemonCapability::VmLaunch)?;
        }
        if matches!(spec, LaunchSpec::LaunchVm { .. }) && self.toolchain.has_flake_override() {
            self.require_capability(DaemonCapability::VmToolchain)?;
        }
        if matches!(spec, LaunchSpec::HostCommand { .. }) {
            self.require_capability(DaemonCapability::HostCommand)?;
        }
        let capabilities = self.capabilities();
        let (wire_host_files, legacy) = encode_open_tab_host_files(host_files, &capabilities);
        let wire_spec = encode_open_tab_launch_spec(spec, &capabilities)?;
        let request = RpcRequest::OpenTab {
            tab_id: tab_id.into_inner(),
            spec: Box::new(wire_spec),
            cols: size.cols(),
            rows: size.rows(),
            host_files: wire_host_files,
            clipboard_host_file: legacy.clipboard,
            mcp_host_file: legacy.mcp,
            agentd_host_file: legacy.agentd,
            toolchain: Box::new(self.toolchain.clone()),
        };
        match self.call(request).await? {
            RpcResponse::OpenedTab(tab) => Ok(tab.into()),
            other => Err(unexpected_reply(other)),
        }
    }

    pub async fn close_tab(&self, tab_id: &TabId) -> Result<bool, DaemonClientError> {
        self.require_capability(DaemonCapability::Tabs)?;
        let request = RpcRequest::CloseTab {
            tab_id: tab_id.as_str().to_owned(),
        };
        match self.call(request).await? {
            RpcResponse::Closed(closed) => Ok(closed),
            other => Err(unexpected_reply(other)),
        }
    }

    pub async fn write_input(&self, tab_id: &TabId, bytes: &[u8]) -> Result<(), DaemonClientError> {
        self.require_capability(DaemonCapability::Tabs)?;
        for chunk in bytes.chunks(INPUT_CHUNK_BYTES) {
            self.call_for_unit(RpcRequest::WriteInput {
                tab_id: tab_id.as_str().to_owned(),
                bytes: chunk.to_vec(),
            })
            .await?;
        }
        Ok(())
    }

    pub async fn resize(
        &self,
        tab_id: &TabId,
        size: TerminalSize,
    ) -> Result<(), DaemonClientError> {
        self.require_capability(DaemonCapability::Tabs)?;
        self.call_for_unit(RpcRequest::Resize {
            tab_id: tab_id.as_str().to_owned(),
            cols: size.cols(),
            rows: size.rows(),
        })
        .await
    }

    pub async fn scroll(&self, tab_id: &TabId, delta_lines: i32) -> Result<(), DaemonClientError> {
        self.require_capability(DaemonCapability::TabScroll)?;
        self.call_for_unit(RpcRequest::Scroll {
            tab_id: tab_id.as_str().to_owned(),
            delta_lines,
        })
        .await
    }

    pub async fn stop_vm(&self, vm_id: &str) -> Result<(), DaemonClientError> {
        self.require_capability(DaemonCapability::StopVm)?;
        self.call_for_unit(RpcRequest::StopVm {
            vm_id: vm_id.to_owned(),
            manager_bin: self.toolchain.manager_bin.clone(),
        })
        .await
    }

    pub async fn send_clipboard_request(
        &self,
        tab_id: &TabId,
        request_id: String,
        op: ClipboardOp,
    ) -> Result<usize, DaemonClientError> {
        self.require_capability(DaemonCapability::ClipboardBridge)?;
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

    pub async fn resolve_host_command(
        &self,
        id: &HostCommandId,
        decision: HostCommandDecision,
    ) -> Result<bool, DaemonClientError> {
        self.require_capability(DaemonCapability::HostCommands)?;
        let request = RpcRequest::ResolveHostCommand {
            id: id.as_str().to_owned(),
            decision: decision.into(),
        };
        match self.call(request).await? {
            RpcResponse::Resolved(resolved) => Ok(resolved),
            other => Err(unexpected_reply(other)),
        }
    }

    pub async fn stop_if_idle(&self) -> Result<DaemonStopOutcome, DaemonClientError> {
        self.require_capability(DaemonCapability::GracefulStop)?;
        match self.call(RpcRequest::StopIfIdle).await? {
            RpcResponse::StopIfIdle { stopped: true, .. } => Ok(DaemonStopOutcome::Stopped),
            RpcResponse::StopIfIdle {
                stopped: false,
                active_sessions,
            } => Ok(DaemonStopOutcome::Busy { active_sessions }),
            other => Err(unexpected_reply(other)),
        }
    }

    pub async fn subscribe_tab(
        &self,
        tab_id: &TabId,
    ) -> Result<Option<TabSubscription>, DaemonClientError> {
        self.require_capability(DaemonCapability::Tabs)?;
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
            Some(other @ SubscribeTabInit::Unknown { .. }) => {
                Err(DaemonClientError::UnexpectedSubscribeReply {
                    reply: Box::new(other),
                })
            }
            None => Err(DaemonClientError::ClosedWithoutReply),
        }
    }

    pub async fn attach_server(
        &self,
        server_id: &str,
    ) -> Result<ServerAttachment, DaemonClientError> {
        let stream = self
            .open_connection(&ClientHello::AttachServer {
                protocol_version: Some(LEGACY_WIRE_COMPAT_VERSION),
                server_id: server_id.to_owned(),
                toolchain: self.toolchain.clone(),
            })
            .await?;
        let attachment = within(
            DaemonExchangeStage::AwaitReply,
            QUICK_EXCHANGE_LIMIT,
            ServerAttachment::accept_welcome(FrameReader::new(stream)),
        )
        .await?;
        self.record_capabilities(attachment.capabilities.clone());
        self.record_build_hash(attachment.daemon_build_hash.as_deref());
        self.record_daemon_pid(attachment.daemon_pid);
        Ok(attachment)
    }

    pub async fn probe_connected_peer(&self) -> Result<ConnectedDaemonPeer, DaemonClientError> {
        let stream = self
            .open_connection(&ClientHello::Rpc(RpcRequest::Ping))
            .await?;
        let credentials = stream
            .peer_cred()
            .map_err(|source| DaemonClientError::PeerCred { source })?;
        let owner_uid = credentials.uid();
        let process_id = credentials
            .pid()
            .and_then(|raw| u32::try_from(raw).ok())
            .filter(|&pid| pid > 0);
        match await_reply(
            QUICK_EXCHANGE_LIMIT,
            FrameReader::new(stream).read::<RpcResponse>(),
        )
        .await?
        {
            Some(RpcResponse::Pong {
                protocol_version,
                daemon_pid,
                capabilities,
                build_hash,
            }) => {
                let negotiated =
                    DaemonCapabilities::from_handshake(capabilities, protocol_version, daemon_pid)?;
                self.record_capabilities(negotiated);
                self.record_build_hash(build_hash.as_deref());
                self.record_daemon_pid(daemon_pid);
                Ok(ConnectedDaemonPeer {
                    reported_pid: daemon_pid,
                    socket_peer_pid: process_id,
                    socket_peer_uid: owner_uid,
                })
            }
            Some(RpcResponse::Failed(error)) => Err(DaemonClientError::Daemon(error)),
            Some(other) => Err(unexpected_reply(other)),
            None => Err(DaemonClientError::ClosedWithoutReply),
        }
    }

    async fn ping(&self) -> Result<(), DaemonClientError> {
        let peer = self.probe_connected_peer().await?;
        debug!(daemon_pid = peer.reported_pid, "pinged terminal daemon");
        Ok(())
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
pub fn resolve_daemon_command(explicit: Option<PathBuf>) -> DaemonCommand {
    if let Some(program) = explicit {
        return DaemonCommand::from(program);
    }
    match env::current_exe() {
        Ok(program) => DaemonCommand::with_args(program, vec![OsString::from(INTERNAL_DAEMON_ARG)]),
        Err(_) => DaemonCommand::from(PathBuf::from(DAEMON_BINARY_NAME)),
    }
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
        | RpcRequest::ResolveHostCommand { .. }
        | RpcRequest::StopIfIdle
        | RpcRequest::Unknown { .. } => QUICK_EXCHANGE_LIMIT,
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

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fs;
    use std::path::PathBuf;

    use beamshift_contracts::ComponentUpdateDecision;
    use tokio::net::UnixListener;
    use uuid::Uuid;

    use super::DaemonClient;
    use crate::frame::{FrameReader, FrameWriter};
    use crate::protocol::{
        ClientHello, DaemonCapabilities, LEGACY_WIRE_COMPAT_VERSION, RpcRequest, RpcResponse,
        VmToolchainWire,
    };
    use crate::run_dir::RunDirectory;

    struct TempDir(PathBuf);

    impl TempDir {
        fn create(label: &str) -> Result<Self, Box<dyn Error>> {
            let path =
                std::env::temp_dir().join(format!("beamshift-dproto-{label}-{}", Uuid::new_v4()));
            fs::create_dir_all(&path)?;
            Ok(Self(path))
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.0)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!("cleanup failed for {}: {err}", self.0.display());
            }
        }
    }

    fn test_toolchain() -> VmToolchainWire {
        VmToolchainWire {
            agentic_vm_flake: None,
            vm_flake_attr: None,
            launcher_bin: None,
            attach_bin: None,
            manager_bin: None,
            nix_bin: PathBuf::from("nix"),
        }
    }

    #[tokio::test]
    async fn daemon_client_records_build_hash_and_compares_uniformly() -> Result<(), Box<dyn Error>>
    {
        let temp = TempDir::create("build-hash")?;
        let run_dir = RunDirectory::new(&temp.0);
        run_dir.create()?;
        let listener = UnixListener::bind(run_dir.socket_path())?;

        let server_task = tokio::spawn(async move {
            for hash in [Some("daemon-v1"), None] {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let (read_half, write_half) = stream.split();
                let mut reader = FrameReader::new(read_half);
                let mut writer = FrameWriter::new(write_half);
                if matches!(
                    reader.read::<ClientHello>().await,
                    Ok(Some(ClientHello::Rpc(RpcRequest::Ping)))
                ) {
                    let pong = RpcResponse::Pong {
                        protocol_version: Some(LEGACY_WIRE_COMPAT_VERSION),
                        daemon_pid: std::process::id(),
                        capabilities: Some(DaemonCapabilities::current_daemon().to_wire()),
                        build_hash: hash.map(ToOwned::to_owned),
                    };
                    if let Err(err) = writer.write(&pong).await {
                        eprintln!("fake daemon pong write failed: {err}");
                    }
                }
            }
        });

        let client = DaemonClient::connect_or_spawn(
            temp.0.clone(),
            PathBuf::from("/nonexistent/beamshift-daemon"),
            test_toolchain(),
        )
        .await?;
        assert_eq!(client.daemon_build_hash().as_deref(), Some("daemon-v1"));
        assert_eq!(
            client.compare_daemon_build_hash(Some("daemon-v1")),
            ComponentUpdateDecision::Unchanged
        );
        assert_eq!(
            client.compare_daemon_build_hash(Some("daemon-v2")),
            ComponentUpdateDecision::UpdateRequired
        );
        assert_eq!(
            client.compare_daemon_build_hash(None),
            ComponentUpdateDecision::Missing
        );

        assert!(client.is_ready().await?);
        assert_eq!(client.daemon_build_hash(), None);
        assert_eq!(
            client.compare_daemon_build_hash(Some("daemon-v2")),
            ComponentUpdateDecision::Missing
        );

        server_task.await?;
        Ok(())
    }

    #[test]
    fn resolve_daemon_command_defaults_to_current_exe_internal_daemon() -> Result<(), Box<dyn Error>>
    {
        let default_cmd = super::resolve_daemon_command(None);
        assert_eq!(default_cmd.program, std::env::current_exe()?);
        assert_eq!(
            default_cmd.args,
            vec![std::ffi::OsString::from(super::INTERNAL_DAEMON_ARG)]
        );

        let explicit = PathBuf::from("/custom/beamshift-daemon");
        let explicit_cmd = super::resolve_daemon_command(Some(explicit.clone()));
        assert_eq!(explicit_cmd.program, explicit);
        assert!(explicit_cmd.args.is_empty());
        Ok(())
    }
}
