// SPDX-License-Identifier: AGPL-3.0-only

mod access_api;
#[cfg(test)]
mod access_api_tests;
#[cfg(test)]
mod access_enforcement_tests;
mod agentd_bridge;
mod agy_brain_files_api;
mod api;
mod assets;
mod attachment_media;
mod attachment_name;
mod attachment_serving;
mod attachments_api;
mod auth;
#[cfg(test)]
mod auth_test_support;
mod board_api;
mod board_attachments;
mod board_attachments_api;
mod board_comments_api;
mod board_drafts_api;
mod board_events_api;
mod board_evidence_api;
mod board_notifier;
mod board_relations_api;
mod board_requests_api;
mod board_snippets_api;
mod bus;
mod change_bridge;
mod clipboard;
mod clock;
mod code_review;
mod daemon_events;
mod dashboard;
mod dispatch;
mod draft_renderer;
mod draft_storage;
mod drafts_api;
mod error;
mod evidence_storage;
mod favicon_api;
mod file_share;
mod files_api;
mod fs_browse;
mod git_hardening;
mod git_prompt;
mod git_prompt_api;
mod git_repos;
mod guest_credentials;
mod handoff_coordinator;
#[cfg(test)]
mod handoff_skip_tests;
mod harness_auth;
mod harness_auth_api;
mod harness_consent_api;
mod harness_policy;
mod headless_sessions_api;
mod home_terminal_api;
mod host_tls_api;
mod hostdo_api;
mod hostdo_reconcile;
mod http_compression;
mod http_ranges;
mod local_attachments;
mod manager_api;
mod manager_attachments;
mod manager_attachments_api;
mod manager_catalog;
mod manager_conversation;
mod manager_records;
mod manager_runner;
mod manager_vm;
mod mcp_auth;
mod mcp_server;
mod mcp_tools;
mod model_identity;
mod model_roles;
mod models_settings_api;
mod opening_tabs;
mod routes;
mod scheduler;
mod schedules_api;
mod scratch;
mod scratch_cleanup;
mod session_git;
mod session_git_api;
mod session_mutex;
mod session_sockets;
mod skill_detect;
mod staged_attachment_store;
mod subagent_api;
mod subagent_manager;
mod supervision_api;
mod tab_launch;
mod task_claims;
mod task_sessions;
mod task_sessions_api;
mod tcp_listener;
mod term_ws;
mod terminal_import_api;
mod title_generator;
mod vm_bridge;
mod vm_files;
mod vms;
mod voice_api;
mod voice_ws;
mod workspace_vcs;
mod worktree_conflicts;
mod worktrees_api;
mod ws;
mod ws_origin;

use std::env;
use std::error::Error;
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::future::Future;
use std::io::{self, IsTerminal};
use std::net::{IpAddr, SocketAddr, TcpListener as StdTcpListener, UdpSocket as StdUdpSocket};
use std::path::{Path, PathBuf};
use std::process::{self, ExitCode};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use axum::Router;
use beamshift_actor::lock_unpoison;
use beamshift_core::change::{ChangeBus, ChangeSignal, ChangeTopic};
use beamshift_core::manager_catalog::ManagerCatalogStore;
use beamshift_core::store::{Database, StoreStatus};
use beamshift_core::terminal::TabId;
use beamshift_daemon_protocol::client::{DaemonClient, DaemonCommand};
use beamshift_daemon_protocol::protocol::VmToolchainWire;
use beamshift_daemon_protocol::run_dir::default_data_dir;
use beamshift_guest_wire::{CLIPBOARD_API_PREFIX, MCP_API_PATH};
use beamshift_harness::HarnessManifest;
use beamshift_isolated_vm::VmToolchain;
use beamshift_ledger::reactivity::DeferSignal;
use beamshift_server::build_info::{
    HandoffIdentityDecision, ServerBuildIdentity, current_executable_sha256,
    current_runtime_env_sha256,
};
use beamshift_server::component_rollout::ComponentRolloutCoordinator;
use beamshift_server::control::{
    ControlClient, ControlClientError, ControlListenerHandoff, ControlRuntime,
    ControlRuntimeConfig, ControlServer, ControlSocket, ControlSocketError, HANDOFF_DRAIN_GRACE,
    HandoffChildSession, HandoffError, HandoffHandler, HandoffHttpAction, HandoffRequest,
    ServerLock, ServerRunDirectory, ServerStatus, TcpListenerHandoff, TcpListenerHandoffReceiver,
    TlsMode, UdpSocketHandoff, format_error_chain, format_handoff_skipped_summary,
    format_handoff_summary, format_startup_summary, resolve_handoff_args_paths,
    sanitize_handoff_args, spawn_detached_server, write_readiness_announcement,
};
use beamshift_server::{ledger_projection, private_files, tls};
use beamshift_store::SqliteStore;
use beamshift_voice::VoiceRuntime;
use clap::Parser;
use rustls::ServerConfig;
use tokio::net::TcpListener;
use tokio::signal;
use tokio::sync::{Mutex, Notify, oneshot};
use tokio::task;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, error, info, warn};
use tracing_subscriber::EnvFilter;
use uuid::Uuid;

use agentd_bridge::AgentdBroker;
use assets::FontAssetCache;
use board_attachments::BoardAttachmentStore;
use board_notifier::{BoardNotifier, BoardNotifierConfig};
use bus::ChangeHub;
use clipboard::ClipboardBroker;
use daemon_events::{DaemonEventHandler, DaemonEventHandlerConfig};
use dashboard::DashboardHub;
use error::ServerError;
use file_share::FileShareBroker;
use git_prompt::GitPromptBroker;
use guest_credentials::GuestCredentials;
use handoff_coordinator::{ServerHandoffCoordinator, ServerHandoffCoordinatorConfig};
use harness_policy::HarnessPolicy;
use local_attachments::LocalAttachmentStore;
use manager_attachments::ManagerAttachmentStore;
use manager_runner::{BackgroundWorkController, ManagerRunner, ManagerRunnerConfig};
use manager_vm::{CatalogRefreshError, ManagerVmPool, ManagerVmPoolConfig};
use mcp_auth::{McpSigningKey, McpTokenBroker, load_or_create_signing_key};
use opening_tabs::{InheritedOpeningTabs, OpeningTabs};
use routes::{ServerContext, build_router};
use scheduler::{Scheduler, SchedulerConfig, SystemScheduleClock};
use scratch_cleanup::ScratchCleanup;
use session_sockets::ActiveSessionSockets;
use staged_attachment_store::{DEFAULT_STAGED_ATTACHMENT_TTL, STAGED_ATTACHMENT_CLEANUP_INTERVAL};
use subagent_manager::{SubagentManager, SubagentManagerConfig};
use tcp_listener::{adopt_tcp_listener, bind_tcp_listener, serve_http_with_handoff};
use title_generator::{AgentdTitleDeriver, TitleGenerator, TitleGeneratorConfig};
use vm_bridge::VmBridgeListener;
use vm_files::VmFileBroker;

fn default_bind_addr() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], beamshift_server::DEFAULT_SERVER_PORT))
}

#[derive(Debug, Parser)]
#[command(name = "beamshift-server", version)]
struct Args {
    #[arg(long)]
    bind: Option<SocketAddr>,
    #[arg(long)]
    data_dir: Option<PathBuf>,
    #[arg(long)]
    fonts_dir: Option<PathBuf>,
    #[arg(long)]
    agentic_vm_flake: Option<String>,
    #[arg(long)]
    vm_flake_attr: Option<String>,
    #[arg(long)]
    vm_launcher: Option<PathBuf>,
    #[arg(long)]
    vm_attach: Option<PathBuf>,
    #[arg(long)]
    vm_manager: Option<PathBuf>,
    #[arg(long)]
    nix_bin: Option<PathBuf>,
    #[arg(long)]
    daemon_bin: Option<PathBuf>,
    #[arg(long)]
    tls: bool,
    #[arg(long, requires = "tls")]
    tailscale_socket: Option<PathBuf>,
    #[arg(long)]
    foreground: bool,
    #[arg(long, hide = true, conflicts_with = "foreground")]
    daemon_child: bool,
    #[arg(long, hide = true, conflicts_with_all = ["foreground", "daemon_child"])]
    handoff_socket: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaunchMode {
    DetachedLauncher,
    DaemonChild,
    Foreground,
    HandoffChild,
}

impl Args {
    const fn launch_mode(&self) -> LaunchMode {
        if self.handoff_socket.is_some() {
            LaunchMode::HandoffChild
        } else if self.foreground {
            LaunchMode::Foreground
        } else if self.daemon_child {
            LaunchMode::DaemonChild
        } else {
            LaunchMode::DetachedLauncher
        }
    }

    fn effective_bind_addr(&self) -> SocketAddr {
        self.bind.unwrap_or_else(default_bind_addr)
    }
}

fn main() -> ExitCode {
    if let Some(updated_path) = baked_paths::path_env_with_baked_git() {
        // SAFETY: Runs on the main thread at process entry before spawning any threads or async runtime.
        unsafe {
            env::set_var("PATH", updated_path);
        }
    }
    let raw_args: Vec<OsString> = env::args_os().collect();
    match dispatch::classify_invocation(&raw_args) {
        dispatch::HostDispatch::GitAskpass => return git_prompt::run_askpass_cli(),
        dispatch::HostDispatch::Ctl(ctl_args) => {
            return beamshift_server::ctl::run_from_args(ctl_args);
        }
        dispatch::HostDispatch::Daemon(daemon_args) => {
            return beamshift_daemon::run_from_args(daemon_args);
        }
        dispatch::HostDispatch::Server => {}
    }
    match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime.block_on(async_main()),
        Err(err) => {
            eprintln!("beamshift-server: failed to initialize async runtime: {err}");
            ExitCode::FAILURE
        }
    }
}

async fn async_main() -> ExitCode {
    let args = Args::parse();
    let launch_mode = args.launch_mode();
    if matches!(
        launch_mode,
        LaunchMode::DetachedLauncher | LaunchMode::Foreground
    ) {
        let data_dir = args.data_dir.clone().unwrap_or_else(default_data_dir);
        let run_dir = ServerRunDirectory::new(&data_dir);
        match ServerLock::acquire(&run_dir) {
            Ok(lock) => drop(lock),
            Err(ControlSocketError::AlreadyRunning {
                control_socket_path,
                ..
            }) => {
                let raw_args: Vec<OsString> = env::args_os().skip(1).collect();
                return match request_running_server_handoff(&control_socket_path, &args, &raw_args)
                    .await
                {
                    Ok(summary) => {
                        print!("{summary}");
                        ExitCode::SUCCESS
                    }
                    Err(err) => {
                        eprintln!("beamshift-server: {}", format_error_chain(&err));
                        ExitCode::FAILURE
                    }
                };
            }
            Err(err) => {
                eprintln!("beamshift-server: {err}");
                return ExitCode::FAILURE;
            }
        }
        if launch_mode == LaunchMode::DetachedLauncher {
            let forwarded_args: Vec<OsString> = env::args_os().skip(1).collect();
            return match spawn_detached_server(&data_dir, &forwarded_args).await {
                Ok(ready) => {
                    print!("{}", format_startup_summary(&ready));
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("beamshift-server: {err}");
                    ExitCode::FAILURE
                }
            };
        }
    }
    init_tracing();
    match run(args, launch_mode).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            error!(%err, "beamshift-server exited with error");
            ExitCode::FAILURE
        }
    }
}

#[derive(Debug)]
enum HandoffRequestError {
    CurrentExe(io::Error),
    CurrentDir(io::Error),
    CanonicalizeDir {
        path: PathBuf,
        source: io::Error,
    },
    SanitizeArgs(HandoffError),
    Handoff(ControlClientError),
    PostHandoffStatus {
        new_pid: u32,
        source: ControlClientError,
    },
}

impl fmt::Display for HandoffRequestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CurrentExe(_) => {
                formatter.write_str("failed to locate current beamshift-server executable")
            }
            Self::CurrentDir(_) => {
                formatter.write_str("failed to determine current working directory for handoff")
            }
            Self::CanonicalizeDir { path, .. } => write!(
                formatter,
                "failed to canonicalize working directory {} for handoff",
                path.display()
            ),
            Self::SanitizeArgs(_) => formatter.write_str("cannot forward launch flags for handoff"),
            Self::Handoff(_) => formatter.write_str("handoff to running server failed"),
            Self::PostHandoffStatus { new_pid, .. } => write!(
                formatter,
                "beamshift-server handed off to pid {new_pid}, but post-handoff status query failed"
            ),
        }
    }
}

impl Error for HandoffRequestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::CurrentExe(source)
            | Self::CurrentDir(source)
            | Self::CanonicalizeDir { source, .. } => Some(source),
            Self::SanitizeArgs(source) => Some(source),
            Self::Handoff(source) | Self::PostHandoffStatus { source, .. } => Some(source),
        }
    }
}

fn collect_utf8_env() -> Vec<(String, String)> {
    env::vars_os()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .collect()
}

async fn resolve_executable_sha256(handle: task::JoinHandle<io::Result<String>>) -> Option<String> {
    match handle.await {
        Ok(Ok(hash)) => Some(hash),
        Ok(Err(err)) => {
            warn!(%err, "failed to compute running beamshift-server executable SHA-256");
            None
        }
        Err(err) => {
            warn!(%err, "failed to join beamshift-server executable hash task");
            None
        }
    }
}

async fn compute_launcher_executable_sha256() -> Option<String> {
    match task::spawn_blocking(current_executable_sha256).await {
        Ok(Ok(hash)) => Some(hash),
        Ok(Err(err)) => {
            eprintln!(
                "beamshift-server: warning: failed to compute executable SHA-256, proceeding with handoff: {err}"
            );
            None
        }
        Err(err) => {
            eprintln!(
                "beamshift-server: warning: failed to join executable SHA-256 task, proceeding with handoff: {err}"
            );
            None
        }
    }
}

fn launch_flags_match_running(args: &Args, running: &ServerStatus) -> bool {
    let running_tls_enabled = running.tls_mode != TlsMode::Disabled;
    if args.tls != running_tls_enabled {
        return false;
    }
    can_reuse_inherited_http_listener(args.bind, running.bind_addr, running.bound_addr)
}

async fn request_running_server_handoff(
    control_socket_path: &Path,
    args: &Args,
    raw_args: &[OsString],
) -> Result<String, HandoffRequestError> {
    let client = ControlClient::new(control_socket_path.to_path_buf());
    match client.status().await {
        Ok(running_status) => {
            if launch_flags_match_running(args, &running_status) {
                let running_identity = running_status.build_identity();
                let incoming_identity = ServerBuildIdentity::current_metadata();
                let incoming_identity =
                    if incoming_identity.needs_executable_sha256_comparison(&running_identity) {
                        let exe_sha256 = compute_launcher_executable_sha256().await;
                        incoming_identity.with_executable_sha256(exe_sha256)
                    } else {
                        incoming_identity
                    };
                if incoming_identity.compare_with_running(&running_identity)
                    == HandoffIdentityDecision::SkipSameBuild
                {
                    return Ok(format_handoff_skipped_summary(&running_status));
                }
            }
        }
        Err(err) => {
            eprintln!(
                "beamshift-server: warning: pre-handoff status check failed, proceeding with handoff: {}",
                format_error_chain(&err)
            );
        }
    }
    let binary_path = env::current_exe().map_err(HandoffRequestError::CurrentExe)?;
    let raw_working_dir = env::current_dir().map_err(HandoffRequestError::CurrentDir)?;
    let working_dir = fs::canonicalize(&raw_working_dir).map_err(|source| {
        HandoffRequestError::CanonicalizeDir {
            path: raw_working_dir,
            source,
        }
    })?;
    let sanitized_args =
        sanitize_handoff_args(raw_args).map_err(HandoffRequestError::SanitizeArgs)?;
    let args = resolve_handoff_args_paths(&sanitized_args, &working_dir);
    let env_vars = collect_utf8_env();
    let new_pid = client
        .handoff(HandoffRequest {
            binary_path,
            args,
            working_dir,
            env: env_vars,
        })
        .await
        .map_err(HandoffRequestError::Handoff)?;
    let status = client
        .status()
        .await
        .map_err(|source| HandoffRequestError::PostHandoffStatus { new_pid, source })?;
    Ok(format_handoff_summary(new_pid, Some(&status)))
}

struct SealedResources {
    harnesses: Arc<HarnessPolicy>,
    tls_config: Option<Arc<ServerConfig>>,
    local_attachments: Arc<LocalAttachmentStore>,
    manager_attachments: Arc<ManagerAttachmentStore>,
    board_attachments: Arc<BoardAttachmentStore>,
    guest_credentials: Arc<GuestCredentials>,
    mcp_signing_key: McpSigningKey,
    daemon: Arc<DaemonClient>,
}

fn open_store_with_status(data_dir: &Path) -> Result<(Arc<SqliteStore>, StoreStatus), ServerError> {
    let store = Arc::new(SqliteStore::open(data_dir).map_err(ServerError::Store)?);
    let status = store.status().map_err(ServerError::Store)?;
    Ok((store, status))
}

async fn prepare_sealed_resources(
    paths: &RuntimePaths,
    tls_enabled: bool,
    bind_ip: IpAddr,
) -> Result<SealedResources, ServerError> {
    let harness_manifest = match baked_paths::resolve_harness_manifest_path() {
        Some(path) => {
            HarnessManifest::load_from_path(&path).map_err(ServerError::HarnessManifest)?
        }
        None => HarnessManifest::default(),
    };
    let harness_layer = Arc::new(
        beamshift_harnesses::load_harness_layer(harness_manifest)
            .map_err(ServerError::HarnessLayer)?,
    );
    let harnesses = Arc::new(HarnessPolicy::new(harness_layer));
    let tls_config = tls_enabled
        .then(|| tls::prepare_server_config(&paths.data_dir, bind_ip).map_err(ServerError::Tls))
        .transpose()?;
    let local_attachments = Arc::new(
        LocalAttachmentStore::open(paths.data_dir.join("uploads"))
            .map_err(ServerError::Attachments)?,
    );
    let manager_attachments = Arc::new(
        ManagerAttachmentStore::open_under_data_dir(&paths.data_dir)
            .map_err(ServerError::ManagerAttachments)?,
    );
    let board_attachments = Arc::new(
        BoardAttachmentStore::open_under_data_dir(&paths.data_dir)
            .map_err(ServerError::BoardAttachments)?,
    );
    let guest_credentials = Arc::new(
        GuestCredentials::start(paths.data_dir.join("guest-credentials"))
            .await
            .map_err(ServerError::GuestCredentials)?,
    );
    let mcp_signing_key = match load_or_create_signing_key(&paths.data_dir) {
        Ok(key) => key,
        Err(err) => {
            guest_credentials.shutdown().await;
            return Err(ServerError::McpAuth(err));
        }
    };
    let daemon = match DaemonClient::connect_or_spawn(
        paths.data_dir.clone(),
        paths.daemon_cmd.clone(),
        vm_toolchain_wire(paths.toolchain.clone()),
    )
    .await
    {
        Ok(daemon) => Arc::new(daemon),
        Err(err) => {
            guest_credentials.shutdown().await;
            return Err(ServerError::Daemon(err));
        }
    };
    Ok(SealedResources {
        harnesses,
        tls_config,
        local_attachments,
        manager_attachments,
        board_attachments,
        guest_credentials,
        mcp_signing_key,
        daemon,
    })
}

fn can_reuse_inherited_http_listener(
    requested_bind: Option<SocketAddr>,
    old_bind_addr: SocketAddr,
    old_bound_addr: SocketAddr,
) -> bool {
    match requested_bind {
        None => true,
        Some(requested) => {
            requested == old_bind_addr
                || requested == old_bound_addr
                || (requested.port() == 0 && requested.ip() == old_bound_addr.ip())
        }
    }
}

enum HandoffHttpPlan {
    ReuseInherited {
        bound_ip: IpAddr,
    },
    PreboundNewPort {
        bind_addr: SocketAddr,
        listener: TcpListener,
        local_addr: SocketAddr,
    },
    NeedsSamePortRebind {
        bind_addr: SocketAddr,
    },
}

impl HandoffHttpPlan {
    const fn action(&self) -> HandoffHttpAction {
        match self {
            Self::ReuseInherited { .. } => HandoffHttpAction::ReuseInherited,
            Self::PreboundNewPort { .. } => HandoffHttpAction::PreboundNewPort,
            Self::NeedsSamePortRebind { .. } => HandoffHttpAction::NeedsSamePortRebind,
        }
    }

    const fn effective_bind_ip(&self) -> IpAddr {
        match self {
            Self::ReuseInherited { bound_ip, .. } => *bound_ip,
            Self::PreboundNewPort { local_addr, .. } => local_addr.ip(),
            Self::NeedsSamePortRebind { bind_addr } => bind_addr.ip(),
        }
    }
}

async fn plan_handoff_http_bind(
    requested_bind: Option<SocketAddr>,
    old_bind_addr: SocketAddr,
    old_bound_addr: SocketAddr,
) -> Result<HandoffHttpPlan, ServerError> {
    if can_reuse_inherited_http_listener(requested_bind, old_bind_addr, old_bound_addr) {
        return Ok(HandoffHttpPlan::ReuseInherited {
            bound_ip: old_bound_addr.ip(),
        });
    }
    let requested = requested_bind.unwrap_or_else(default_bind_addr);
    if requested.port() != 0
        && requested.port() == old_bound_addr.port()
        && requested.ip() != old_bound_addr.ip()
    {
        return Ok(HandoffHttpPlan::NeedsSamePortRebind {
            bind_addr: requested,
        });
    }
    let (listener, local_addr) = bind_tcp_listener(requested).await?;
    Ok(HandoffHttpPlan::PreboundNewPort {
        bind_addr: requested,
        listener,
        local_addr,
    })
}

enum PreparedVmBridge {
    None,
    Prebound(VmBridgeListener),
    Inherited(StdTcpListener),
}

fn needs_default_vm_bridge() -> bool {
    env_non_empty("BEAMSHIFT_CLIPBOARD_BASE_URL").is_none()
        || env_non_empty("BEAMSHIFT_MCP_URL").is_none()
        || env_non_empty("BEAMSHIFT_AGENTD_URL").is_none()
}

struct RuntimePaths {
    toolchain: VmToolchain,
    daemon_cmd: DaemonCommand,
    data_dir: PathBuf,
    fonts_dir: Option<PathBuf>,
}

fn resolve_runtime_paths(args: &Args) -> Result<RuntimePaths, ServerError> {
    let daemon_cmd = dispatch::resolve_daemon_command(args.daemon_bin.clone())
        .map_err(|source| ServerError::CurrentExe { source })?;
    Ok(RuntimePaths {
        toolchain: resolve_toolchain(args),
        daemon_cmd,
        data_dir: args.data_dir.clone().unwrap_or_else(default_data_dir),
        fonts_dir: baked_paths::resolve_fonts_dir(args.fonts_dir.clone()),
    })
}

async fn run(args: Args, launch_mode: LaunchMode) -> Result<(), ServerError> {
    if launch_mode == LaunchMode::HandoffChild {
        let handoff_socket = args.handoff_socket.clone().ok_or_else(|| {
            ServerError::Handoff(HandoffError::Aborted {
                reason: String::from("missing --handoff-socket path"),
            })
        })?;
        return run_handoff_child(args, handoff_socket).await;
    }

    let exe_hash_task = task::spawn_blocking(current_executable_sha256);
    let paths = resolve_runtime_paths(&args)?;
    let run_dir = ServerRunDirectory::new(&paths.data_dir);
    let bind_addr = args.effective_bind_addr();
    let server_lock = ServerLock::acquire(&run_dir).map_err(ServerError::ControlSocket)?;
    let control_socket = server_lock
        .bind_control_socket()
        .map_err(ServerError::ControlSocket)?;
    let tailscale_socket = tls::resolve_tailscale_socket(args.tailscale_socket.as_deref());
    let (listener, local_addr) = bind_tcp_listener(bind_addr).await?;
    let http3_socket = open_http3_socket(args.tls, local_addr, None);
    let sealed = prepare_sealed_resources(&paths, args.tls, bind_addr.ip()).await?;
    let (store, status) = match open_store_with_status(&paths.data_dir) {
        Ok(opened) => opened,
        Err(err) => {
            sealed.guest_credentials.shutdown().await;
            return Err(err);
        }
    };
    let shutdown = CancellationToken::new();
    let shutdown_runner = Arc::new(OnceLock::<Arc<ManagerRunner>>::new());
    let shutdown_watcher = spawn_shutdown_watcher(
        &shutdown,
        &shutdown_runner,
        launch_mode,
        &sealed.guest_credentials,
    )
    .await?;
    let executable_sha256 = resolve_executable_sha256(exe_hash_task).await;
    unseal_and_serve(UnsealInputs {
        paths,
        run_dir,
        launch_mode,
        bind_addr,
        listener,
        local_addr,
        http3_socket,
        prepared_vm_bridge: PreparedVmBridge::None,
        tailscale_socket,
        server_lock,
        control_socket,
        store,
        status,
        sealed,
        executable_sha256,
        shutdown,
        shutdown_runner,
        shutdown_watcher,
        inherited_opening_tabs: Vec::new(),
        inherited_opening_scratch_dirs: Vec::new(),
        handoff_started_at_ms: None,
        handoff_session: None,
    })
    .await
}

async fn report_handoff_boot_error<T>(
    session: &mut HandoffChildSession,
    result: Result<T, ServerError>,
) -> Result<T, ServerError> {
    if let Err(err) = &result {
        session.send_failed(format_error_chain(err)).await;
    }
    result
}

async fn run_handoff_child(args: Args, handoff_socket: PathBuf) -> Result<(), ServerError> {
    let exe_hash_task = task::spawn_blocking(current_executable_sha256);
    let mut session = HandoffChildSession::connect(&handoff_socket)
        .await
        .map_err(ServerError::Handoff)?;
    let hello = receive_handoff_hello(&mut session).await?;
    let paths = resolve_runtime_paths(&args)?;
    let run_dir = ServerRunDirectory::new(&paths.data_dir);
    let tailscale_socket = tls::resolve_tailscale_socket(args.tailscale_socket.as_deref());

    let http_plan = report_handoff_boot_error(
        &mut session,
        plan_handoff_http_bind(args.bind, hello.bind_addr, hello.bound_addr).await,
    )
    .await?;
    let prebound_vm_bridge = report_handoff_boot_error(
        &mut session,
        prebind_handoff_vm_bridge(args.tls, hello.vm_bridge_addr, &paths.data_dir),
    )
    .await?;
    let sealed = report_handoff_boot_error(
        &mut session,
        prepare_sealed_resources(&paths, args.tls, http_plan.effective_bind_ip()).await,
    )
    .await?;

    let shutdown = CancellationToken::new();
    let shutdown_runner = Arc::new(OnceLock::<Arc<ManagerRunner>>::new());
    let shutdown_watcher = report_handoff_boot_error(
        &mut session,
        spawn_shutdown_watcher(
            &shutdown,
            &shutdown_runner,
            LaunchMode::HandoffChild,
            &sealed.guest_credentials,
        )
        .await,
    )
    .await?;

    let executable_sha256 = resolve_executable_sha256(exe_hash_task).await;

    let received = match complete_handoff_transfer(
        &mut session,
        http_plan,
        args.tls,
        args.bind,
        &run_dir,
        prebound_vm_bridge,
    )
    .await
    {
        Ok(received) => received,
        Err(err) => {
            shutdown.cancel();
            sealed.guest_credentials.shutdown().await;
            join_background_task(shutdown_watcher, "shutdown signal watcher").await;
            return Err(err);
        }
    };

    let (store, status, shutdown_watcher) = open_handoff_store_or_cleanup(
        &paths.data_dir,
        &mut session,
        &shutdown,
        &sealed.guest_credentials,
        shutdown_watcher,
    )
    .await?;

    unseal_and_serve(UnsealInputs {
        paths,
        run_dir,
        launch_mode: LaunchMode::HandoffChild,
        bind_addr: received.bind_addr,
        listener: received.listener,
        local_addr: received.local_addr,
        http3_socket: received.http3_socket,
        prepared_vm_bridge: received.prepared_vm_bridge,
        tailscale_socket,
        server_lock: received.server_lock,
        control_socket: received.control_socket,
        store,
        status,
        sealed,
        executable_sha256,
        shutdown,
        shutdown_runner,
        shutdown_watcher,
        inherited_opening_tabs: received.inherited_opening_tabs,
        inherited_opening_scratch_dirs: received.inherited_opening_scratch_dirs,
        handoff_started_at_ms: received.handoff_started_at_ms,
        handoff_session: Some(session),
    })
    .await
}

fn open_http3_socket(
    tls_enabled: bool,
    local_addr: SocketAddr,
    inherited: Option<StdUdpSocket>,
) -> Option<StdUdpSocket> {
    if !tls_enabled {
        return None;
    }
    inherited.or_else(|| {
        StdUdpSocket::bind(local_addr)
            .inspect_err(|err| {
                warn!(%local_addr, %err, "failed to bind HTTP/3 socket; serving HTTPS over TCP only");
            })
            .ok()
    })
}

struct ReceivedHandoffResources {
    bind_addr: SocketAddr,
    listener: TcpListener,
    local_addr: SocketAddr,
    http3_socket: Option<StdUdpSocket>,
    prepared_vm_bridge: PreparedVmBridge,
    server_lock: ServerLock,
    control_socket: ControlSocket,
    inherited_opening_tabs: Vec<TabId>,
    inherited_opening_scratch_dirs: Vec<PathBuf>,
    handoff_started_at_ms: Option<i64>,
}

fn prebind_handoff_vm_bridge(
    tls_enabled: bool,
    old_vm_bridge_addr: Option<SocketAddr>,
    data_dir: &Path,
) -> Result<Option<VmBridgeListener>, ServerError> {
    if tls_enabled && old_vm_bridge_addr.is_none() && needs_default_vm_bridge() {
        VmBridgeListener::bind(data_dir)
            .map(Some)
            .map_err(ServerError::VmBridge)
    } else {
        Ok(None)
    }
}

async fn open_handoff_store_or_cleanup(
    data_dir: &Path,
    session: &mut HandoffChildSession,
    shutdown: &CancellationToken,
    guest_credentials: &GuestCredentials,
    shutdown_watcher: task::JoinHandle<()>,
) -> Result<(Arc<SqliteStore>, StoreStatus, task::JoinHandle<()>), ServerError> {
    match open_store_with_status(data_dir) {
        Ok((store, status)) => Ok((store, status, shutdown_watcher)),
        Err(err) => {
            shutdown.cancel();
            guest_credentials.shutdown().await;
            join_background_task(shutdown_watcher, "shutdown signal watcher").await;
            session.send_failed(format_error_chain(&err)).await;
            Err(err)
        }
    }
}

async fn receive_handoff_hello(
    session: &mut HandoffChildSession,
) -> Result<beamshift_server::control::HandoffHello, ServerError> {
    match session.receive_hello().await {
        Ok(hello) => Ok(hello),
        Err(err) => {
            if !matches!(
                err,
                HandoffError::ConnectionClosed | HandoffError::Aborted { .. }
            ) {
                session.send_failed(format_error_chain(&err)).await;
            }
            Err(ServerError::Handoff(err))
        }
    }
}

async fn complete_handoff_transfer(
    session: &mut HandoffChildSession,
    http_plan: HandoffHttpPlan,
    tls_enabled: bool,
    requested_bind: Option<SocketAddr>,
    run_dir: &ServerRunDirectory,
    prebound_vm_bridge: Option<VmBridgeListener>,
) -> Result<ReceivedHandoffResources, ServerError> {
    session
        .send_sealed_ready(process::id(), http_plan.action(), true)
        .await
        .map_err(ServerError::Handoff)?;

    let resolved_http = match http_plan {
        HandoffHttpPlan::NeedsSamePortRebind { bind_addr } => {
            if let Err(err) = session.await_http_listener_released().await {
                if !matches!(
                    err,
                    HandoffError::ConnectionClosed | HandoffError::Aborted { .. }
                ) {
                    session.send_failed(format_error_chain(&err)).await;
                }
                return Err(ServerError::Handoff(err));
            }
            let (listener, local_addr) = match bind_tcp_listener(bind_addr).await {
                Ok(bound) => bound,
                Err(err) => {
                    session.send_failed(format_error_chain(&err)).await;
                    return Err(err);
                }
            };
            session
                .send_http_rebind_ready()
                .await
                .map_err(ServerError::Handoff)?;
            Some((listener, local_addr, bind_addr))
        }
        HandoffHttpPlan::PreboundNewPort {
            bind_addr,
            listener,
            local_addr,
        } => Some((listener, local_addr, bind_addr)),
        HandoffHttpPlan::ReuseInherited { .. } => None,
    };

    let (metadata, transferred) = match session.receive_transfer().await {
        Ok(received) => received,
        Err(err) => {
            if !matches!(
                err,
                HandoffError::ConnectionClosed | HandoffError::Aborted { .. }
            ) {
                session.send_failed(format_error_chain(&err)).await;
            }
            return Err(ServerError::Handoff(err));
        }
    };

    let (server_lock, control_socket, listener, local_addr, bind_addr) =
        match adopt_transferred_resources(
            run_dir,
            requested_bind,
            resolved_http,
            &metadata,
            transferred.server_lock,
            transferred.control_listener,
            transferred.http_listener,
        ) {
            Ok(adopted) => adopted,
            Err(err) => {
                session.send_failed(format_error_chain(&err)).await;
                return Err(err);
            }
        };

    let prepared_vm_bridge = match (prebound_vm_bridge, transferred.vm_bridge_listener) {
        (Some(prebound), inherited) => {
            drop(inherited);
            PreparedVmBridge::Prebound(prebound)
        }
        (None, Some(inherited)) => PreparedVmBridge::Inherited(inherited),
        (None, None) => PreparedVmBridge::None,
    };

    Ok(ReceivedHandoffResources {
        bind_addr,
        listener,
        local_addr,
        http3_socket: open_http3_socket(tls_enabled, local_addr, transferred.http_udp_socket),
        prepared_vm_bridge,
        server_lock,
        control_socket,
        inherited_opening_tabs: metadata
            .opening_tab_ids
            .into_iter()
            .map(TabId::new)
            .collect(),
        inherited_opening_scratch_dirs: metadata.opening_scratch_dirs,
        handoff_started_at_ms: metadata.handoff_started_at_ms,
    })
}

fn adopt_transferred_resources(
    run_dir: &ServerRunDirectory,
    requested_bind: Option<SocketAddr>,
    resolved_http: Option<(TcpListener, SocketAddr, SocketAddr)>,
    metadata: &beamshift_server::control::HandoffTransferMetadata,
    lock_file: Option<fs::File>,
    control_listener: Option<std::os::unix::net::UnixListener>,
    http_listener: Option<StdTcpListener>,
) -> Result<
    (
        ServerLock,
        ControlSocket,
        TcpListener,
        SocketAddr,
        SocketAddr,
    ),
    ServerError,
> {
    let lock_file = lock_file.ok_or_else(|| {
        ServerError::Handoff(HandoffError::Aborted {
            reason: String::from("missing transferred server lock descriptor"),
        })
    })?;
    let server_lock = ServerLock::from_inherited(lock_file, run_dir.clone())
        .map_err(ServerError::ControlSocket)?;
    let control_socket = match control_listener {
        Some(std_control) => {
            ControlSocket::from_inherited(std_control, run_dir.control_socket_path())
                .map_err(ServerError::ControlSocket)?
        }
        None => server_lock
            .bind_control_socket()
            .map_err(ServerError::ControlSocket)?,
    };
    let (listener, local_addr, bind_addr) = if let Some(already_bound) = resolved_http {
        drop(http_listener);
        already_bound
    } else {
        let std_http = http_listener.ok_or_else(|| {
            ServerError::Handoff(HandoffError::Aborted {
                reason: String::from("missing transferred HTTP listener descriptor"),
            })
        })?;
        let (listener, local_addr) = adopt_tcp_listener(std_http, metadata.bound_addr)?;
        let effective_bind = requested_bind.unwrap_or(metadata.bind_addr);
        (listener, local_addr, effective_bind)
    };
    Ok((server_lock, control_socket, listener, local_addr, bind_addr))
}

struct UnsealInputs {
    paths: RuntimePaths,
    run_dir: ServerRunDirectory,
    launch_mode: LaunchMode,
    bind_addr: SocketAddr,
    listener: TcpListener,
    local_addr: SocketAddr,
    http3_socket: Option<StdUdpSocket>,
    prepared_vm_bridge: PreparedVmBridge,
    tailscale_socket: tls::TailscaleSocketConfig,
    server_lock: ServerLock,
    control_socket: ControlSocket,
    store: Arc<SqliteStore>,
    status: StoreStatus,
    sealed: SealedResources,
    executable_sha256: Option<String>,
    shutdown: CancellationToken,
    shutdown_runner: Arc<OnceLock<Arc<ManagerRunner>>>,
    shutdown_watcher: task::JoinHandle<()>,
    inherited_opening_tabs: Vec<TabId>,
    inherited_opening_scratch_dirs: Vec<PathBuf>,
    handoff_started_at_ms: Option<i64>,
    handoff_session: Option<HandoffChildSession>,
}

async fn notify_handoff_error(session: &mut Option<HandoffChildSession>, err: &ServerError) {
    if let Some(session) = session.as_mut() {
        session.send_failed(format_error_chain(err)).await;
    }
}

fn build_component_rollouts(
    daemon: &Arc<DaemonClient>,
    bus: &Arc<ChangeHub>,
) -> Arc<ComponentRolloutCoordinator> {
    let bus_for_rollout = Arc::clone(bus);
    Arc::new(
        ComponentRolloutCoordinator::for_daemon(
            Arc::clone(daemon),
            beamshift_server::build_info::DAEMON_BUILD_HASH,
        )
        .with_on_change(Arc::new(move || {
            bus_for_rollout.push(ChangeSignal::new(ChangeTopic::DaemonRollout));
        })),
    )
}

async fn spawn_shutdown_watcher(
    shutdown: &CancellationToken,
    shutdown_runner: &Arc<OnceLock<Arc<ManagerRunner>>>,
    launch_mode: LaunchMode,
    guest_credentials: &GuestCredentials,
) -> Result<task::JoinHandle<()>, ServerError> {
    let ignore_hangup = matches!(
        launch_mode,
        LaunchMode::DaemonChild | LaunchMode::HandoffChild
    );
    match watch_shutdown_signal(shutdown.clone(), Arc::clone(shutdown_runner), ignore_hangup) {
        Ok(fut) => Ok(tokio::spawn(fut)),
        Err(err) => {
            guest_credentials.shutdown().await;
            Err(err)
        }
    }
}

async fn unseal_and_serve(inputs: UnsealInputs) -> Result<(), ServerError> {
    let mut handoff_session = inputs.handoff_session;
    let (bus, tabs_changed) = ChangeHub::new();
    let bus = Arc::new(bus);
    let tls_enabled = inputs.sealed.tls_config.is_some();

    let guest_credentials_for_error = Arc::clone(&inputs.sealed.guest_credentials);
    let brokers = match build_vm_brokers(
        inputs.local_addr,
        tls_enabled,
        &inputs.paths.data_dir,
        &inputs.store,
        inputs.sealed.guest_credentials,
        inputs.sealed.mcp_signing_key,
        inputs.prepared_vm_bridge,
    ) {
        Ok(brokers) => brokers,
        Err(err) => {
            inputs.shutdown.cancel();
            guest_credentials_for_error.shutdown().await;
            join_background_task(inputs.shutdown_watcher, "shutdown signal watcher").await;
            notify_handoff_error(&mut handoff_session, &err).await;
            return Err(err);
        }
    };
    let vm_bridge_addr = brokers.listener.as_ref().map(VmBridgeListener::address);
    let started_at_ms = clock::current_unix_millis();
    let background_stop = inputs.shutdown.child_token();
    let handoff_notice = CancellationToken::new();
    let component_rollouts = build_component_rollouts(&inputs.sealed.daemon, &bus);
    let initialized = initialize_runtime(StartupRuntimeInputs {
        paths: inputs.paths,
        store: inputs.store,
        harnesses: inputs.sealed.harnesses,
        local_attachments: inputs.sealed.local_attachments,
        manager_attachments: inputs.sealed.manager_attachments,
        board_attachments: inputs.sealed.board_attachments,
        daemon: inputs.sealed.daemon,
        component_rollouts: Arc::clone(&component_rollouts),
        bus,
        tabs_changed,
        brokers,
        tls_enabled,
        handoff_notice,
        background_stop: background_stop.clone(),
        shutdown: inputs.shutdown,
        shutdown_runner: inputs.shutdown_runner,
        shutdown_watcher: inputs.shutdown_watcher,
        inherited_opening_tabs: inputs.inherited_opening_tabs,
        inherited_opening_scratch_dirs: inputs.inherited_opening_scratch_dirs,
        handoff_started_at_ms: inputs.handoff_started_at_ms,
    })
    .await;
    let Some((context, tasks, vm_bridge_handoff, hostdo_deny_handle)) = (match initialized {
        Ok(ready) => ready,
        Err(err) => {
            notify_handoff_error(&mut handoff_session, &err).await;
            return Err(err);
        }
    }) else {
        return Ok(());
    };
    let (http3, http3_handoff) = inputs.http3_socket.map(prepare_http3_listener).unzip();
    let lifecycle = build_serve_lifecycle(BuildServeLifecycleInputs {
        launch_mode: inputs.launch_mode,
        run_dir: inputs.run_dir,
        bind_addr: inputs.bind_addr,
        local_addr: inputs.local_addr,
        vm_bridge_addr,
        tls_enabled,
        started_at_ms,
        executable_sha256: inputs.executable_sha256,
        tailscale_socket: inputs.tailscale_socket.path.clone(),
        context: &context,
        component_rollouts: &component_rollouts,
        background_stop,
        control_socket: inputs.control_socket,
        server_lock: inputs.server_lock,
        vm_bridge_handoff,
        http3,
        http3_handoff,
        hostdo_deny_handle,
        handoff_session,
        tasks,
    });
    serve_and_shutdown(
        inputs.listener,
        inputs.local_addr,
        inputs.sealed.tls_config,
        inputs.tailscale_socket,
        &context,
        inputs.status,
        lifecycle,
    )
    .await
}

fn prepare_http3_listener(socket: StdUdpSocket) -> (tls::Http3Listener, UdpSocketHandoff) {
    let (handoff, handoff_rx) = UdpSocketHandoff::pair();
    (tls::Http3Listener { socket, handoff_rx }, handoff)
}

struct BuildServeLifecycleInputs<'a> {
    launch_mode: LaunchMode,
    run_dir: ServerRunDirectory,
    bind_addr: SocketAddr,
    local_addr: SocketAddr,
    vm_bridge_addr: Option<SocketAddr>,
    tls_enabled: bool,
    started_at_ms: i64,
    executable_sha256: Option<String>,
    tailscale_socket: PathBuf,
    context: &'a Arc<ServerContext>,
    component_rollouts: &'a Arc<ComponentRolloutCoordinator>,
    background_stop: CancellationToken,
    control_socket: ControlSocket,
    server_lock: ServerLock,
    vm_bridge_handoff: Option<TcpListenerHandoff>,
    http3: Option<tls::Http3Listener>,
    http3_handoff: Option<UdpSocketHandoff>,
    hostdo_deny_handle: Arc<Mutex<Option<task::JoinHandle<()>>>>,
    handoff_session: Option<HandoffChildSession>,
    tasks: BackgroundTasks,
}

fn build_serve_lifecycle(inputs: BuildServeLifecycleInputs<'_>) -> ServeLifecycle {
    let server_lock = Arc::new(StdMutex::new(Some(inputs.server_lock)));
    let detached_for_handoff = Arc::new(StdMutex::new(false));
    let (http_handoff, http_handoff_rx) = TcpListenerHandoff::pair();
    let (control_handoff, control_handoff_rx) = ControlListenerHandoff::pair();
    let handoff_handler: Arc<dyn HandoffHandler> = Arc::new(ServerHandoffCoordinator::new(
        ServerHandoffCoordinatorConfig {
            run_dir: inputs.run_dir.clone(),
            bind_addr: inputs.bind_addr,
            bound_addr: inputs.local_addr,
            vm_bridge_addr: inputs.vm_bridge_addr,
            tls_enabled: inputs.tls_enabled,
            context: Arc::clone(inputs.context),
            background_stop: inputs.background_stop,
            http_handoff,
            http3_handoff: inputs.http3_handoff,
            vm_bridge_handoff: inputs.vm_bridge_handoff,
            control_handoff,
            server_lock: Arc::clone(&server_lock),
            hostdo_deny_handle: Arc::clone(&inputs.hostdo_deny_handle),
            detached_for_handoff: Arc::clone(&detached_for_handoff),
        },
    ));
    let control_runtime = build_control_runtime(ControlRuntimeInputs {
        context: inputs.context,
        component_rollouts: inputs.component_rollouts,
        handoff_handler,
        started_at_ms: inputs.started_at_ms,
        executable_sha256: inputs.executable_sha256,
        bind_addr: inputs.bind_addr,
        bound_addr: inputs.local_addr,
        vm_bridge_addr: inputs.vm_bridge_addr,
        tls_enabled: inputs.tls_enabled,
        tailscale_socket: inputs.tailscale_socket,
        control_socket_path: inputs.control_socket.path().to_path_buf(),
        log_path: inputs.run_dir.log_path(),
    });
    let control_server = ControlServer::spawn_with_handoff(
        inputs.control_socket,
        Arc::clone(&control_runtime),
        control_handoff_rx,
    );
    ServeLifecycle {
        launch_mode: inputs.launch_mode,
        control_runtime,
        control_server,
        server_lock,
        http_handoff_rx,
        http3: inputs.http3,
        hostdo_deny_handle: inputs.hostdo_deny_handle,
        detached_for_handoff,
        handoff_session: inputs.handoff_session,
        tasks: inputs.tasks,
    }
}

struct ControlRuntimeInputs<'a> {
    context: &'a Arc<ServerContext>,
    component_rollouts: &'a Arc<ComponentRolloutCoordinator>,
    handoff_handler: Arc<dyn HandoffHandler>,
    started_at_ms: i64,
    executable_sha256: Option<String>,
    bind_addr: SocketAddr,
    bound_addr: SocketAddr,
    vm_bridge_addr: Option<SocketAddr>,
    tls_enabled: bool,
    tailscale_socket: PathBuf,
    control_socket_path: PathBuf,
    log_path: PathBuf,
}

fn build_control_runtime(inputs: ControlRuntimeInputs<'_>) -> Arc<ControlRuntime> {
    let manager_runner_for_stop = Arc::clone(&inputs.context.manager_runner);
    let daemon_for_status = Arc::clone(&inputs.context.daemon);
    let rollouts_for_status = Arc::clone(inputs.component_rollouts);
    Arc::new(ControlRuntime::new(ControlRuntimeConfig {
        pid: process::id(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        web_assets_hash: assets::web_assets_hash().to_owned(),
        components: beamshift_server::build_info::component_versions(),
        executable_sha256: inputs.executable_sha256,
        runtime_env_sha256: Some(current_runtime_env_sha256()),
        running_daemon_hash: Some(Arc::new(move || daemon_for_status.daemon_build_hash())),
        component_rollouts: Some(Arc::new(move || rollouts_for_status.reports())),
        boot_id: inputs.context.boot_id.clone(),
        started_at_ms: inputs.started_at_ms,
        bind_addr: inputs.bind_addr,
        bound_addr: inputs.bound_addr,
        vm_bridge_addr: inputs.vm_bridge_addr,
        tls_enabled: inputs.tls_enabled,
        tailscale_socket: inputs.tailscale_socket,
        data_dir: inputs.context.data_dir.clone(),
        control_socket_path: inputs.control_socket_path,
        log_path: inputs.log_path,
        store: Arc::clone(&inputs.context.store),
        shutdown: inputs.context.shutdown.clone(),
        on_stop: Some(Arc::new(move || {
            manager_runner_for_stop.begin_detach_for_shutdown();
        })),
        handoff_handler: Some(inputs.handoff_handler),
    }))
}

struct StartupRuntimeInputs {
    paths: RuntimePaths,
    store: Arc<SqliteStore>,
    harnesses: Arc<HarnessPolicy>,
    local_attachments: Arc<LocalAttachmentStore>,
    manager_attachments: Arc<ManagerAttachmentStore>,
    board_attachments: Arc<BoardAttachmentStore>,
    daemon: Arc<DaemonClient>,
    component_rollouts: Arc<ComponentRolloutCoordinator>,
    bus: Arc<ChangeHub>,
    tabs_changed: DeferSignal,
    brokers: VmBrokers,
    tls_enabled: bool,
    handoff_notice: CancellationToken,
    background_stop: CancellationToken,
    shutdown: CancellationToken,
    shutdown_runner: Arc<OnceLock<Arc<ManagerRunner>>>,
    shutdown_watcher: task::JoinHandle<()>,
    inherited_opening_tabs: Vec<TabId>,
    inherited_opening_scratch_dirs: Vec<PathBuf>,
    handoff_started_at_ms: Option<i64>,
}

type InitializedRuntime = (
    Arc<ServerContext>,
    BackgroundTasks,
    Option<TcpListenerHandoff>,
    Arc<Mutex<Option<task::JoinHandle<()>>>>,
);

struct RuntimeTaskInputs {
    daemon_event_relay: task::JoinHandle<()>,
    inherited_opening_release: Option<task::JoinHandle<()>>,
    tabs_changed: DeferSignal,
    manager_tasks: ManagerBackgroundTasks,
    vm_bridge_listener: Option<VmBridgeListener>,
    component_rollouts: Arc<ComponentRolloutCoordinator>,
    background_stop: CancellationToken,
    shutdown_watcher: task::JoinHandle<()>,
    host_command_tasks: TaskTracker,
}

type FinalizedRuntimeTasks = (
    BackgroundTasks,
    Option<TcpListenerHandoff>,
    Arc<Mutex<Option<task::JoinHandle<()>>>>,
);

fn finalize_runtime_tasks(
    context: &Arc<ServerContext>,
    inputs: RuntimeTaskInputs,
) -> FinalizedRuntimeTasks {
    let hostdo_deny_handle = Arc::new(Mutex::new(Some(inputs.manager_tasks.hostdo_deny)));
    let (tasks, vm_bridge_handoff) = start_background_tasks(
        context,
        BackgroundTaskInputs {
            daemon_event_relay: inputs.daemon_event_relay,
            inherited_opening_release: inputs.inherited_opening_release,
            tabs_changed: inputs.tabs_changed,
            manager_pressure_evictor: inputs.manager_tasks.pressure_evictor,
            manager_runner_loop: inputs.manager_tasks.runner_loop,
            manager_startup_recovery: inputs.manager_tasks.startup_recovery,
            vm_bridge_listener: inputs.vm_bridge_listener,
            component_rollouts: inputs.component_rollouts,
            background_stop: inputs.background_stop,
            shutdown_watcher: inputs.shutdown_watcher,
            host_command_tasks: inputs.host_command_tasks,
        },
    );
    (tasks, vm_bridge_handoff, hostdo_deny_handle)
}

struct SharedRuntimeCoordinators {
    host_command_tasks: TaskTracker,
    dashboard: Arc<DashboardHub>,
    schedule_notify: Arc<Notify>,
    board_notify: Arc<Notify>,
    project_lifecycle_lock: Arc<Mutex<()>>,
}

impl SharedRuntimeCoordinators {
    fn start(background_stop: &CancellationToken) -> Self {
        let dashboard = Arc::new(DashboardHub::new());
        dashboard.start_background_vitals(background_stop);
        Self {
            host_command_tasks: TaskTracker::new(),
            dashboard,
            schedule_notify: Arc::new(Notify::new()),
            board_notify: Arc::new(Notify::new()),
            project_lifecycle_lock: Arc::new(Mutex::new(())),
        }
    }
}

async fn initialize_runtime(
    inputs: StartupRuntimeInputs,
) -> Result<Option<InitializedRuntime>, ServerError> {
    let boot_id = Uuid::new_v4().to_string();
    let daemon_manager_vms: Arc<OnceLock<Arc<ManagerVmPool>>> = Arc::new(OnceLock::new());
    let ConnectedRuntimeDaemon {
        state: connected,
        daemon_event_relay,
        inherited_opening_release,
        shutdown_watcher,
    } = attach_runtime_daemon(AttachDaemonInputs {
        boot_id: &boot_id,
        data_dir: inputs.paths.data_dir.clone(),
        daemon: inputs.daemon,
        component_rollouts: &inputs.component_rollouts,
        local_attachments: inputs.local_attachments,
        manager_attachments: inputs.manager_attachments,
        board_attachments: inputs.board_attachments,
        store: &inputs.store,
        bus: &inputs.bus,
        brokers: &inputs.brokers,
        manager_vms: Arc::clone(&daemon_manager_vms),
        background_stop: &inputs.background_stop,
        shutdown: &inputs.shutdown,
        shutdown_watcher: inputs.shutdown_watcher,
        inherited_opening_tabs: inputs.inherited_opening_tabs,
        inherited_opening_scratch_dirs: inputs.inherited_opening_scratch_dirs,
    })
    .await?;
    let coords = SharedRuntimeCoordinators::start(&inputs.background_stop);
    let Some((manager_runtime, daemon_event_relay, inherited_opening_release, shutdown_watcher)) =
        init_manager_or_cleanup(
            ManagerStartupInputs {
                data_dir: inputs.paths.data_dir.clone(),
                toolchain: inputs.paths.toolchain,
                store: &inputs.store,
                harnesses: &inputs.harnesses,
                daemon: &connected.daemon,
                project_lifecycle_lock: &coords.project_lifecycle_lock,
                bus: &inputs.bus,
                brokers: &inputs.brokers,
                dashboard: &coords.dashboard,
                schedule_notify: &coords.schedule_notify,
                board_notify: &coords.board_notify,
                shutdown: &inputs.background_stop,
                shutdown_runner: &inputs.shutdown_runner,
                daemon_manager_vms: &daemon_manager_vms,
                handoff_started_at_ms: inputs.handoff_started_at_ms,
            },
            daemon_event_relay,
            inherited_opening_release,
            shutdown_watcher,
        )
        .await?
    else {
        return Ok(None);
    };
    let (context, manager_tasks, vm_bridge_listener) =
        build_server_context(ServerContextBuildInputs {
            data_dir: inputs.paths.data_dir,
            fonts_dir: inputs.paths.fonts_dir,
            store: inputs.store,
            harnesses: inputs.harnesses,
            connected,
            component_rollouts: Arc::clone(&inputs.component_rollouts),
            project_lifecycle_lock: coords.project_lifecycle_lock,
            host_command_tasks: coords.host_command_tasks.clone(),
            bus: inputs.bus,
            schedule_notify: coords.schedule_notify,
            board_notify: coords.board_notify,
            brokers: inputs.brokers,
            manager_runtime,
            dashboard: coords.dashboard,
            tls_enabled: inputs.tls_enabled,
            boot_id,
            handoff_notice: inputs.handoff_notice,
            shutdown: inputs.shutdown,
        })
        .map_err(ServerError::Favicon)?;
    let (tasks, vm_bridge_handoff, hostdo_deny_handle) = finalize_runtime_tasks(
        &context,
        RuntimeTaskInputs {
            daemon_event_relay,
            inherited_opening_release,
            tabs_changed: inputs.tabs_changed,
            manager_tasks,
            vm_bridge_listener,
            component_rollouts: inputs.component_rollouts,
            background_stop: inputs.background_stop,
            shutdown_watcher,
            host_command_tasks: coords.host_command_tasks,
        },
    );
    Ok(Some((
        context,
        tasks,
        vm_bridge_handoff,
        hostdo_deny_handle,
    )))
}

struct ServerContextBuildInputs {
    data_dir: PathBuf,
    fonts_dir: Option<PathBuf>,
    store: Arc<SqliteStore>,
    harnesses: Arc<HarnessPolicy>,
    connected: ConnectedDaemonState,
    component_rollouts: Arc<ComponentRolloutCoordinator>,
    project_lifecycle_lock: Arc<Mutex<()>>,
    host_command_tasks: TaskTracker,
    bus: Arc<ChangeHub>,
    schedule_notify: Arc<Notify>,
    board_notify: Arc<Notify>,
    brokers: VmBrokers,
    manager_runtime: ManagerRuntime,
    dashboard: Arc<DashboardHub>,
    tls_enabled: bool,
    boot_id: String,
    handoff_notice: CancellationToken,
    shutdown: CancellationToken,
}

fn build_server_context(
    inputs: ServerContextBuildInputs,
) -> Result<
    (
        Arc<ServerContext>,
        ManagerBackgroundTasks,
        Option<VmBridgeListener>,
    ),
    favicon_api::FaviconInitError,
> {
    let favicon_cache = Arc::new(favicon_api::FaviconCache::new()?);
    let host_tls = Arc::new(tls::TailscaleTlsState::new(
        Arc::clone(&inputs.bus) as Arc<dyn ChangeBus>
    ));
    let git_prompts = Arc::new(GitPromptBroker::new(
        inputs.data_dir.clone(),
        Arc::clone(&inputs.bus) as Arc<dyn ChangeBus>,
    ));
    let manager_tasks = inputs.manager_runtime.tasks;
    let vm_bridge_listener = inputs.brokers.listener;
    let draft_renderer = Arc::new(draft_renderer::ChromiumDraftRenderer::new(
        &inputs.data_dir,
        inputs.fonts_dir.clone(),
    ));
    let context = Arc::new(ServerContext {
        voice: Arc::new(VoiceRuntime::new(&inputs.data_dir)),
        data_dir: inputs.data_dir,
        store: inputs.store,
        harnesses: inputs.harnesses,
        daemon: inputs.connected.daemon,
        component_rollouts: inputs.component_rollouts,
        vm_attach_lock: Arc::new(Mutex::new(())),
        project_lifecycle_lock: inputs.project_lifecycle_lock,
        git_sync_locks: Arc::new(session_git::SessionGitSyncLocks::default()),
        git_prompts,
        host_command_conclusions: inputs.connected.host_command_conclusions,
        host_command_tasks: inputs.host_command_tasks,
        scratch_cleanup: inputs.connected.scratch_cleanup,
        host_tls,
        bus: inputs.bus,
        schedule_notify: inputs.schedule_notify,
        board_notify: inputs.board_notify,
        guest_credentials: inputs.brokers.guest_credentials,
        clipboard: inputs.brokers.clipboard,
        mcp_auth: inputs.brokers.mcp_auth,
        agentd: inputs.brokers.agentd,
        manager_vms: inputs.manager_runtime.pool,
        manager_runner: inputs.manager_runtime.runner,
        subagents: inputs.manager_runtime.subagents,
        title_generator: inputs.manager_runtime.title_generator,
        vm_files: Arc::new(VmFileBroker::new()),
        file_shares: Arc::new(FileShareBroker::new()),
        dashboard: inputs.dashboard,
        local_attachments: inputs.connected.local_attachments,
        manager_attachments: inputs.connected.manager_attachments,
        board_attachments: inputs.connected.board_attachments,
        opening_tabs: inputs.connected.opening_tabs,
        session_sockets: Arc::new(ActiveSessionSockets::new()),
        fonts: FontAssetCache::new(inputs.fonts_dir),
        draft_renderer,
        favicon_cache,
        tls_enabled: inputs.tls_enabled,
        boot_id: inputs.boot_id,
        handoff_notice: inputs.handoff_notice,
        shutdown: inputs.shutdown,
    });
    Ok((context, manager_tasks, vm_bridge_listener))
}

struct ConnectedDaemonState {
    daemon: Arc<DaemonClient>,
    scratch_cleanup: Arc<ScratchCleanup>,
    local_attachments: Arc<LocalAttachmentStore>,
    manager_attachments: Arc<ManagerAttachmentStore>,
    board_attachments: Arc<BoardAttachmentStore>,
    opening_tabs: Arc<OpeningTabs>,
    host_command_conclusions: Arc<Mutex<()>>,
}

struct ConnectedRuntimeDaemon {
    state: ConnectedDaemonState,
    daemon_event_relay: task::JoinHandle<()>,
    inherited_opening_release: Option<task::JoinHandle<()>>,
    shutdown_watcher: task::JoinHandle<()>,
}

struct AttachDaemonInputs<'a> {
    boot_id: &'a str,
    data_dir: PathBuf,
    daemon: Arc<DaemonClient>,
    component_rollouts: &'a Arc<ComponentRolloutCoordinator>,
    local_attachments: Arc<LocalAttachmentStore>,
    manager_attachments: Arc<ManagerAttachmentStore>,
    board_attachments: Arc<BoardAttachmentStore>,
    store: &'a Arc<SqliteStore>,
    bus: &'a Arc<ChangeHub>,
    brokers: &'a VmBrokers,
    manager_vms: Arc<OnceLock<Arc<ManagerVmPool>>>,
    background_stop: &'a CancellationToken,
    shutdown: &'a CancellationToken,
    shutdown_watcher: task::JoinHandle<()>,
    inherited_opening_tabs: Vec<TabId>,
    inherited_opening_scratch_dirs: Vec<PathBuf>,
}

async fn attach_runtime_daemon(
    inputs: AttachDaemonInputs<'_>,
) -> Result<ConnectedRuntimeDaemon, ServerError> {
    let AttachDaemonInputs {
        boot_id,
        data_dir,
        daemon,
        component_rollouts,
        local_attachments,
        manager_attachments,
        board_attachments,
        store,
        bus,
        brokers,
        manager_vms,
        background_stop,
        shutdown,
        shutdown_watcher,
        inherited_opening_tabs,
        inherited_opening_scratch_dirs,
    } = inputs;
    let scratch_cleanup = Arc::new(ScratchCleanup::new(Arc::clone(store)));
    manager_attachments
        .reconcile_startup(DEFAULT_STAGED_ATTACHMENT_TTL)
        .await;
    board_attachments
        .reconcile_startup(DEFAULT_STAGED_ATTACHMENT_TTL)
        .await;
    let opening_tabs = Arc::new(OpeningTabs::default());
    let inherited_guard: Option<InheritedOpeningTabs> = if inherited_opening_tabs.is_empty()
        && inherited_opening_scratch_dirs.is_empty()
    {
        None
    } else {
        Some(opening_tabs.seed_inherited(inherited_opening_tabs, inherited_opening_scratch_dirs))
    };
    let host_command_conclusions = Arc::new(Mutex::new(()));
    let rollouts_for_events = Arc::clone(component_rollouts);
    let daemon_handler = DaemonEventHandler::new(DaemonEventHandlerConfig {
        server_id: boot_id.to_owned(),
        data_dir,
        store: Arc::clone(store),
        clipboard: Arc::clone(&brokers.clipboard),
        mcp_auth: Arc::clone(&brokers.mcp_auth),
        agentd: Arc::clone(&brokers.agentd),
        manager_vms,
        scratch_cleanup: Arc::clone(&scratch_cleanup),
        local_attachments: Arc::clone(&local_attachments),
        opening_tabs: Arc::clone(&opening_tabs),
        bus: Arc::clone(bus),
        host_command_conclusions: Arc::clone(&host_command_conclusions),
        component_rollouts: Some(rollouts_for_events),
    });
    let events = match daemon_handler.attach(&daemon).await {
        Ok(events) => events,
        Err(err) => {
            drop(inherited_guard);
            shutdown.cancel();
            brokers.guest_credentials.shutdown().await;
            join_background_task(shutdown_watcher, "shutdown signal watcher").await;
            return Err(ServerError::Daemon(err));
        }
    };
    let inherited_opening_release = inherited_guard.map(|guard| {
        let stop = background_stop.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = stop.cancelled() => {}
                () = tokio::time::sleep(HANDOFF_DRAIN_GRACE) => {}
            }
            drop(guard);
        })
    });
    let daemon_event_relay =
        tokio::spawn(daemon_handler.run(Arc::clone(&daemon), events, background_stop.clone()));
    Ok(ConnectedRuntimeDaemon {
        state: ConnectedDaemonState {
            daemon,
            scratch_cleanup,
            local_attachments,
            manager_attachments,
            board_attachments,
            opening_tabs,
            host_command_conclusions,
        },
        daemon_event_relay,
        inherited_opening_release,
        shutdown_watcher,
    })
}

struct ManagerStartupInputs<'a> {
    data_dir: PathBuf,
    toolchain: VmToolchain,
    store: &'a Arc<SqliteStore>,
    harnesses: &'a Arc<HarnessPolicy>,
    daemon: &'a Arc<DaemonClient>,
    project_lifecycle_lock: &'a Arc<Mutex<()>>,
    bus: &'a Arc<ChangeHub>,
    brokers: &'a VmBrokers,
    dashboard: &'a Arc<DashboardHub>,
    schedule_notify: &'a Arc<Notify>,
    board_notify: &'a Arc<Notify>,
    shutdown: &'a CancellationToken,
    shutdown_runner: &'a Arc<OnceLock<Arc<ManagerRunner>>>,
    daemon_manager_vms: &'a Arc<OnceLock<Arc<ManagerVmPool>>>,
    handoff_started_at_ms: Option<i64>,
}

type StartedManager = (
    ManagerRuntime,
    task::JoinHandle<()>,
    Option<task::JoinHandle<()>>,
    task::JoinHandle<()>,
);

async fn init_manager_or_cleanup(
    inputs: ManagerStartupInputs<'_>,
    daemon_event_relay: task::JoinHandle<()>,
    inherited_opening_release: Option<task::JoinHandle<()>>,
    shutdown_watcher: task::JoinHandle<()>,
) -> Result<Option<StartedManager>, ServerError> {
    let shutdown = inputs.shutdown;
    let brokers = inputs.brokers;
    let dashboard = inputs.dashboard;
    let outcome = start_manager_runtime(inputs);
    match outcome {
        Ok(Some(runtime)) => Ok(Some((
            runtime,
            daemon_event_relay,
            inherited_opening_release,
            shutdown_watcher,
        ))),
        Ok(None) => {
            cleanup_interrupted_startup(
                shutdown,
                brokers,
                dashboard,
                daemon_event_relay,
                inherited_opening_release,
                shutdown_watcher,
            )
            .await;
            Ok(None)
        }
        Err(err) => {
            cleanup_interrupted_startup(
                shutdown,
                brokers,
                dashboard,
                daemon_event_relay,
                inherited_opening_release,
                shutdown_watcher,
            )
            .await;
            Err(err)
        }
    }
}

async fn cleanup_interrupted_startup(
    shutdown: &CancellationToken,
    brokers: &VmBrokers,
    dashboard: &DashboardHub,
    daemon_event_relay: task::JoinHandle<()>,
    inherited_opening_release: Option<task::JoinHandle<()>>,
    shutdown_watcher: task::JoinHandle<()>,
) {
    shutdown.cancel();
    brokers.agentd.shutdown();
    dashboard.shutdown().await;
    join_background_task(daemon_event_relay, "terminal daemon event").await;
    join_optional_task(inherited_opening_release, "inherited opening tabs release").await;
    brokers.guest_credentials.shutdown().await;
    join_background_task(shutdown_watcher, "shutdown signal watcher").await;
}

struct BackgroundTaskInputs {
    daemon_event_relay: task::JoinHandle<()>,
    inherited_opening_release: Option<task::JoinHandle<()>>,
    tabs_changed: DeferSignal,
    manager_pressure_evictor: task::JoinHandle<()>,
    manager_runner_loop: task::JoinHandle<()>,
    manager_startup_recovery: task::JoinHandle<()>,
    vm_bridge_listener: Option<VmBridgeListener>,
    component_rollouts: Arc<ComponentRolloutCoordinator>,
    background_stop: CancellationToken,
    shutdown_watcher: task::JoinHandle<()>,
    host_command_tasks: TaskTracker,
}

fn start_background_tasks(
    context: &Arc<ServerContext>,
    inputs: BackgroundTaskInputs,
) -> (BackgroundTasks, Option<TcpListenerHandoff>) {
    context
        .dashboard
        .start_snapshot_maintainer(Arc::clone(context));
    let bg_stop = inputs.background_stop;
    let shutdown = context.shutdown.clone();
    let change_bridge = spawn_change_bridge(
        &context.store,
        inputs.tabs_changed,
        &context.voice,
        Arc::clone(&context.session_sockets),
        Arc::clone(&context.bus),
        bg_stop.clone(),
    );
    let voice_reaper = context.voice.spawn_idle_reaper(bg_stop.clone());
    let component_rollout_loop = inputs.component_rollouts.spawn(bg_stop.clone());
    let scheduler_loop = Scheduler::new(SchedulerConfig {
        store: Arc::clone(&context.store),
        harnesses: Arc::clone(&context.harnesses),
        project_lifecycle_lock: Arc::clone(&context.project_lifecycle_lock),
        manager_runner: Arc::clone(&context.manager_runner),
        bus: Arc::clone(&context.bus),
        schedule_notify: Arc::clone(&context.schedule_notify),
        shutdown: bg_stop.clone(),
        clock: Arc::new(SystemScheduleClock),
    })
    .spawn();
    let board_notifier_loop = BoardNotifier::new(BoardNotifierConfig {
        store: Arc::clone(&context.store),
        manager_runner: Arc::clone(&context.manager_runner),
        bus: Arc::clone(&context.bus),
        board_notify: Arc::clone(&context.board_notify),
        shutdown: bg_stop.clone(),
        debounce: Duration::from_millis(board_events_api::DEFAULT_DEBOUNCE_MS),
    })
    .spawn();
    let subagent_notification_loop = context.subagents.spawn_notification_flusher();
    let title_generator_loop = context.title_generator.spawn();
    let staged_attachment_reaper = spawn_staged_attachment_reaper(
        Arc::clone(&context.manager_attachments),
        Arc::clone(&context.board_attachments),
        bg_stop,
    );
    let (vm_bridge_server, vm_bridge_handoff) = match inputs.vm_bridge_listener {
        Some(bridge) => {
            let (server, handoff) = bridge.spawn_with_handoff(Arc::clone(context), shutdown);
            (Some(server), Some(handoff))
        }
        None => (None, None),
    };
    let tasks = BackgroundTasks {
        daemon_event_relay: inputs.daemon_event_relay,
        inherited_opening_release: inputs.inherited_opening_release,
        change_bridge,
        voice_reaper,
        component_rollout_loop,
        scheduler_loop,
        board_notifier_loop,
        subagent_notification_loop,
        title_generator_loop,
        staged_attachment_reaper,
        manager_pressure_evictor: inputs.manager_pressure_evictor,
        manager_runner_loop: inputs.manager_runner_loop,
        manager_startup_recovery: inputs.manager_startup_recovery,
        vm_bridge_server,
        startup_catalog_refresh: spawn_initial_catalog_refresh(
            &context.store,
            &context.harnesses,
            &context.manager_vms,
        ),
        shutdown_watcher: inputs.shutdown_watcher,
        host_command_tasks: inputs.host_command_tasks,
    };
    (tasks, vm_bridge_handoff)
}

struct ManagerBackgroundTasks {
    hostdo_deny: task::JoinHandle<()>,
    pressure_evictor: task::JoinHandle<()>,
    runner_loop: task::JoinHandle<()>,
    startup_recovery: task::JoinHandle<()>,
}

struct ManagerRuntime {
    pool: Arc<ManagerVmPool>,
    runner: Arc<ManagerRunner>,
    subagents: Arc<SubagentManager>,
    title_generator: Arc<TitleGenerator>,
    tasks: ManagerBackgroundTasks,
}

fn start_manager_runtime(
    inputs: ManagerStartupInputs<'_>,
) -> Result<Option<ManagerRuntime>, ServerError> {
    let ManagerStartupInputs {
        data_dir,
        toolchain,
        store,
        harnesses,
        daemon,
        project_lifecycle_lock,
        bus,
        brokers,
        dashboard,
        schedule_notify,
        board_notify,
        shutdown,
        shutdown_runner,
        daemon_manager_vms,
        handoff_started_at_ms,
    } = inputs;
    let pool = Arc::new(ManagerVmPool::new(ManagerVmPoolConfig {
        data_dir,
        toolchain,
        store: Arc::clone(store),
        harnesses: Arc::clone(harnesses),
        bus: Arc::clone(bus),
        agentd: Arc::clone(&brokers.agentd),
        mcp_auth: Arc::clone(&brokers.mcp_auth),
        memory_samples: dashboard.subscribe_memory_samples(),
        shutdown: shutdown.clone(),
    }));
    if daemon_manager_vms.set(Arc::clone(&pool)).is_err() {
        debug!("daemon manager VM pool hook was already initialized");
    }
    let (runner, wake_rx) = ManagerRunner::new(ManagerRunnerConfig {
        store: Arc::clone(store),
        harnesses: Arc::clone(harnesses),
        bus: Arc::clone(bus),
        agentd: Arc::clone(&brokers.agentd),
        manager_vms: Arc::clone(&pool),
        schedule_notify: Arc::clone(schedule_notify),
        board_notify: Arc::clone(board_notify),
        shutdown: shutdown.clone(),
    });
    let subagents = SubagentManager::new(SubagentManagerConfig {
        store: Arc::clone(store),
        harnesses: Arc::clone(harnesses),
        bus: Arc::clone(bus),
        agentd: Arc::clone(&brokers.agentd),
        mcp_auth: Arc::clone(&brokers.mcp_auth),
        manager_vms: Arc::clone(&pool),
        manager_runner: Arc::clone(&runner),
        shutdown: shutdown.clone(),
    });
    runner.register_background_work(Arc::clone(&subagents) as Arc<dyn BackgroundWorkController>);
    if shutdown_runner.set(Arc::clone(&runner)).is_err() {
        debug!("shutdown manager runner hook was already initialized");
    }
    wire_dead_adopted_vm_listener(&pool, &runner, &subagents);
    let title_generator = build_manager_title_generator(
        store,
        harnesses,
        bus,
        &brokers.agentd,
        &pool,
        &runner,
        shutdown,
    );
    if shutdown.is_cancelled() {
        return Ok(None);
    }
    let tasks = spawn_manager_background_tasks(
        &pool,
        &runner,
        &subagents,
        wake_rx,
        build_startup_mutex_context(
            store,
            &runner,
            &pool,
            daemon,
            &brokers.mcp_auth,
            project_lifecycle_lock,
        ),
        shutdown,
        handoff_started_at_ms,
    )?;
    Ok(Some(ManagerRuntime {
        pool,
        runner,
        subagents,
        title_generator,
        tasks,
    }))
}

fn spawn_manager_background_tasks(
    pool: &Arc<ManagerVmPool>,
    runner: &Arc<ManagerRunner>,
    subagents: &Arc<SubagentManager>,
    wake_rx: tokio::sync::mpsc::UnboundedReceiver<beamshift_core::ledger::ConversationId>,
    startup_mutex_ctx: session_mutex::SessionMutexContext,
    shutdown: &CancellationToken,
    handoff_started_at_ms: Option<i64>,
) -> Result<ManagerBackgroundTasks, ServerError> {
    let hostdo_deny = pool
        .spawn_hostdo_deny_socket()
        .map_err(ServerError::ManagerVm)?;
    let pressure_evictor = pool.spawn_pressure_evictor();
    let (startup_ready_tx, startup_ready_rx) = oneshot::channel();
    let runner_loop = runner.spawn_loop(wake_rx, Some(startup_ready_rx));
    let startup_recovery = spawn_manager_startup_recovery(
        Arc::clone(pool),
        Arc::clone(runner),
        Arc::clone(subagents),
        startup_mutex_ctx,
        shutdown.clone(),
        handoff_started_at_ms,
        startup_ready_tx,
    );
    Ok(ManagerBackgroundTasks {
        hostdo_deny,
        pressure_evictor,
        runner_loop,
        startup_recovery,
    })
}

fn build_manager_title_generator(
    store: &Arc<SqliteStore>,
    harnesses: &Arc<HarnessPolicy>,
    bus: &Arc<ChangeHub>,
    agentd: &Arc<AgentdBroker>,
    pool: &Arc<ManagerVmPool>,
    runner: &Arc<ManagerRunner>,
    shutdown: &CancellationToken,
) -> Arc<TitleGenerator> {
    let title_deriver = Arc::new(AgentdTitleDeriver::new(
        Arc::clone(store),
        Arc::clone(agentd),
        Arc::clone(pool),
        Arc::clone(runner),
    ));
    TitleGenerator::new(TitleGeneratorConfig {
        store: Arc::clone(store),
        harnesses: Arc::clone(harnesses),
        bus: Arc::clone(bus),
        deriver: title_deriver,
        shutdown: shutdown.clone(),
    })
}

fn build_startup_mutex_context(
    store: &Arc<SqliteStore>,
    runner: &Arc<ManagerRunner>,
    pool: &Arc<ManagerVmPool>,
    daemon: &Arc<DaemonClient>,
    mcp_auth: &Arc<McpTokenBroker>,
    project_lifecycle_lock: &Arc<Mutex<()>>,
) -> session_mutex::SessionMutexContext {
    session_mutex::SessionMutexContext {
        store: Arc::clone(store),
        manager_runner: Arc::clone(runner),
        manager_vms: Arc::clone(pool),
        daemon: Arc::clone(daemon),
        mcp_auth: Arc::clone(mcp_auth),
        project_lifecycle_lock: Arc::clone(project_lifecycle_lock),
    }
}

fn spawn_manager_startup_recovery(
    pool: Arc<ManagerVmPool>,
    runner: Arc<ManagerRunner>,
    subagents: Arc<SubagentManager>,
    session_mutex: session_mutex::SessionMutexContext,
    shutdown: CancellationToken,
    handoff_started_at_ms: Option<i64>,
    startup_ready_tx: oneshot::Sender<()>,
) -> task::JoinHandle<()> {
    tokio::spawn(async move {
        pool.reconcile_startup().await;
        if shutdown.is_cancelled() {
            return;
        }
        runner
            .recover_interrupted_conversations(handoff_started_at_ms)
            .await;
        subagents.recover_on_startup().await;
        if shutdown.is_cancelled() {
            return;
        }
        runner.unlatch();
        runner
            .wake_pending_conversations_on_startup(&session_mutex)
            .await;
        if startup_ready_tx.send(()).is_err() {
            debug!("manager runner loop stopped before startup recovery completed");
        }
        if handoff_started_at_ms.is_some() {
            tokio::select! {
                () = shutdown.cancelled() => return,
                () = tokio::time::sleep(HANDOFF_DRAIN_GRACE) => {}
            }
            runner
                .wake_pending_conversations_on_startup(&session_mutex)
                .await;
        }
    })
}

fn wire_dead_adopted_vm_listener(
    pool: &ManagerVmPool,
    runner: &Arc<ManagerRunner>,
    subagents: &Arc<SubagentManager>,
) {
    let runner_for_dead_vm = Arc::clone(runner);
    let subagents_for_dead_vm = Arc::clone(subagents);
    pool.set_dead_adopted_vm_listener(Arc::new(move |conv_id| {
        let runner = Arc::clone(&runner_for_dead_vm);
        let subagents = Arc::clone(&subagents_for_dead_vm);
        Box::pin(async move {
            subagents.fail_running_for_dead_adopted_vm(conv_id).await;
            runner.recover_dead_adopted_vm_conversation(conv_id).await;
        })
    }));
}

struct ServeLifecycle {
    launch_mode: LaunchMode,
    control_runtime: Arc<ControlRuntime>,
    control_server: task::JoinHandle<()>,
    server_lock: Arc<StdMutex<Option<ServerLock>>>,
    http_handoff_rx: TcpListenerHandoffReceiver,
    http3: Option<tls::Http3Listener>,
    hostdo_deny_handle: Arc<Mutex<Option<task::JoinHandle<()>>>>,
    detached_for_handoff: Arc<StdMutex<bool>>,
    handoff_session: Option<HandoffChildSession>,
    tasks: BackgroundTasks,
}

async fn serve_and_shutdown(
    listener: TcpListener,
    local_addr: SocketAddr,
    tls_config: Option<Arc<ServerConfig>>,
    tailscale_socket: tls::TailscaleSocketConfig,
    context: &Arc<ServerContext>,
    status: StoreStatus,
    lifecycle: ServeLifecycle,
) -> Result<(), ServerError> {
    let ServeLifecycle {
        launch_mode,
        control_runtime,
        control_server,
        server_lock,
        http_handoff_rx,
        http3,
        hostdo_deny_handle,
        detached_for_handoff,
        mut handoff_session,
        tasks,
    } = lifecycle;
    let router = build_router(Arc::clone(context));
    log_server_listening(local_addr, tls_config.is_some(), &context.store, status);
    let tls = tls_config.map(|config| TlsServing {
        config,
        tailscale: tls::TailscaleTlsResolver::new(
            tailscale_socket,
            Arc::clone(&context.host_tls),
            context.shutdown.clone(),
        ),
        http3,
    });
    let serve_task = tokio::spawn(serve_router(
        listener,
        tls,
        router,
        context.shutdown.clone(),
        http_handoff_rx,
    ));
    task::yield_now().await;

    if let Some(mut session) = handoff_session.take() {
        if let Err(err) = session.send_active(process::id()).await {
            context.manager_runner.begin_detach_for_shutdown();
            context.shutdown.cancel();
            join_background_task(serve_task, "HTTP server").await;
            shutdown_background_tasks(
                context,
                tasks,
                control_server,
                hostdo_deny_handle,
                &detached_for_handoff,
            )
            .await;
            drop(lock_unpoison(&server_lock).take());
            return Err(ServerError::Handoff(err));
        }
        drop(session);
    } else if launch_mode == LaunchMode::DaemonChild {
        let ready = control_runtime.build_ready().await;
        if let Err(err) = write_readiness_announcement(&ready) {
            context.manager_runner.begin_detach_for_shutdown();
            context.shutdown.cancel();
            join_background_task(serve_task, "HTTP server").await;
            shutdown_background_tasks(
                context,
                tasks,
                control_server,
                hostdo_deny_handle,
                &detached_for_handoff,
            )
            .await;
            drop(lock_unpoison(&server_lock).take());
            return Err(ServerError::DaemonLaunch(err));
        }
    }

    join_background_task(serve_task, "HTTP server").await;
    context.manager_runner.begin_detach_for_shutdown();
    context.shutdown.cancel();
    shutdown_background_tasks(
        context,
        tasks,
        control_server,
        hostdo_deny_handle,
        &detached_for_handoff,
    )
    .await;
    drop(lock_unpoison(&server_lock).take());
    Ok(())
}

struct BackgroundTasks {
    daemon_event_relay: task::JoinHandle<()>,
    inherited_opening_release: Option<task::JoinHandle<()>>,
    change_bridge: task::JoinHandle<()>,
    voice_reaper: task::JoinHandle<()>,
    component_rollout_loop: task::JoinHandle<()>,
    scheduler_loop: task::JoinHandle<()>,
    board_notifier_loop: task::JoinHandle<()>,
    subagent_notification_loop: task::JoinHandle<()>,
    title_generator_loop: task::JoinHandle<()>,
    staged_attachment_reaper: task::JoinHandle<()>,
    manager_pressure_evictor: task::JoinHandle<()>,
    manager_runner_loop: task::JoinHandle<()>,
    manager_startup_recovery: task::JoinHandle<()>,
    vm_bridge_server: Option<task::JoinHandle<()>>,
    startup_catalog_refresh: Option<task::JoinHandle<()>>,
    shutdown_watcher: task::JoinHandle<()>,
    host_command_tasks: TaskTracker,
}

async fn shutdown_background_tasks(
    context: &ServerContext,
    tasks: BackgroundTasks,
    control_server: task::JoinHandle<()>,
    hostdo_deny_handle: Arc<Mutex<Option<task::JoinHandle<()>>>>,
    detached_for_handoff: &StdMutex<bool>,
) {
    join_background_task(control_server, "control socket server").await;
    context.clipboard.clear_pending();
    join_background_task(tasks.component_rollout_loop, "component rollout loop").await;
    join_background_task(tasks.scheduler_loop, "scheduler loop").await;
    join_background_task(tasks.board_notifier_loop, "board notifier loop").await;
    join_background_task(
        tasks.subagent_notification_loop,
        "subagent notification loop",
    )
    .await;
    join_background_task(tasks.title_generator_loop, "title generator loop").await;
    join_background_task(
        tasks.staged_attachment_reaper,
        "staged attachment expiration reaper",
    )
    .await;
    context.title_generator.shutdown().await;
    let already_detached = *lock_unpoison(detached_for_handoff);
    if !already_detached {
        context.manager_runner.detach_for_shutdown().await;
        context.manager_vms.detach_for_shutdown().await;
        context.agentd.shutdown();
    }
    context.dashboard.shutdown().await;
    context.vm_files.shutdown().await;
    join_background_task(tasks.daemon_event_relay, "terminal daemon event").await;
    if let Some(inherited_opening_release) = tasks.inherited_opening_release {
        join_background_task(inherited_opening_release, "inherited opening tabs release").await;
    }
    join_background_task(tasks.change_bridge, "change bridge").await;
    join_background_task(tasks.voice_reaper, "voice recognizer reaper").await;
    join_background_task(tasks.manager_startup_recovery, "manager startup recovery").await;
    join_background_task(tasks.manager_runner_loop, "manager runner loop").await;
    if let Some(manager_hostdo_deny) = hostdo_deny_handle.lock().await.take() {
        join_background_task(manager_hostdo_deny, "manager hostdo deny socket").await;
    }
    join_background_task(
        tasks.manager_pressure_evictor,
        "manager VM memory pressure evictor",
    )
    .await;
    if let Some(vm_bridge_server) = tasks.vm_bridge_server {
        join_background_task(vm_bridge_server, "VM bridge server").await;
    }
    if let Some(startup_catalog_refresh) = tasks.startup_catalog_refresh {
        join_background_task(startup_catalog_refresh, "initial manager catalog refresh").await;
    }
    join_background_task(tasks.shutdown_watcher, "shutdown signal watcher").await;
    drain_task_tracker(tasks.host_command_tasks, "host command decision").await;
    context.guest_credentials.shutdown().await;
}

fn spawn_staged_attachment_reaper(
    manager_attachments: Arc<ManagerAttachmentStore>,
    board_attachments: Arc<BoardAttachmentStore>,
    shutdown: CancellationToken,
) -> task::JoinHandle<()> {
    tokio::spawn(async move {
        let start = tokio::time::Instant::now() + STAGED_ATTACHMENT_CLEANUP_INTERVAL;
        let mut interval = tokio::time::interval_at(start, STAGED_ATTACHMENT_CLEANUP_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = shutdown.cancelled() => break,
                _ = interval.tick() => {
                    manager_attachments
                        .prune_expired(DEFAULT_STAGED_ATTACHMENT_TTL)
                        .await;
                    board_attachments
                        .prune_expired(DEFAULT_STAGED_ATTACHMENT_TTL)
                        .await;
                }
            }
        }
    })
}

fn spawn_initial_catalog_refresh(
    store: &Arc<SqliteStore>,
    harnesses: &Arc<HarnessPolicy>,
    manager_vms: &Arc<ManagerVmPool>,
) -> Option<task::JoinHandle<()>> {
    match (
        harnesses.allowed_harnesses(store),
        store.list_catalog_models(),
    ) {
        (Ok(allowed), Ok(models))
            if allowed
                .iter()
                .all(|harness| models.iter().any(|model| model.harness == *harness)) =>
        {
            return None;
        }
        (Ok(_), Ok(_)) => {}
        (Err(err), _) | (_, Err(err)) => {
            warn!(%err, "failed to inspect cached manager catalog on startup");
            return None;
        }
    }
    let manager_vms = Arc::clone(manager_vms);
    Some(tokio::spawn(async move {
        let outcome = manager_vms.refresh_catalog().await;
        match outcome {
            Ok(report) => {
                for err in report.errors {
                    warn!(
                        harness = ?err.harness,
                        message = %err.message,
                        "startup manager catalog discovery reported harness error"
                    );
                }
            }
            Err(CatalogRefreshError::Cancelled) => {}
            Err(err) => {
                warn!(%err, "startup manager catalog refresh did not populate models");
            }
        }
    }))
}

fn log_server_listening(
    local_addr: SocketAddr,
    tls_enabled: bool,
    store: &SqliteStore,
    status: StoreStatus,
) {
    info!(
        %local_addr,
        scheme = if tls_enabled { "https" } else { "http" },
        store = %store.path().display(),
        schema_version = status.schema_version.as_u32(),
        wal = status.wal_enabled,
        "beamshift-server listening"
    );
}

async fn join_optional_task(task: Option<task::JoinHandle<()>>, name: &'static str) {
    if let Some(handle) = task {
        join_background_task(handle, name).await;
    }
}

async fn join_background_task(task: task::JoinHandle<()>, name: &'static str) {
    if let Err(err) = task.await {
        error!(%err, task = name, "background task ended abnormally");
    }
}

async fn drain_task_tracker(tracker: TaskTracker, name: &'static str) {
    if !tracker.close() {
        error!(tasks = name, "task tracker was closed before shutdown");
    }
    tracker.wait().await;
}

fn spawn_change_bridge(
    store: &Arc<SqliteStore>,
    tabs_changed: DeferSignal,
    voice: &VoiceRuntime,
    session_sockets: Arc<crate::session_sockets::ActiveSessionSockets>,
    bus: Arc<ChangeHub>,
    shutdown: CancellationToken,
) -> task::JoinHandle<()> {
    let store = Arc::clone(store);
    let committed = store.change_log().consumer();
    let voice_model_changes = voice.subscribe_model_install_changes();
    tokio::spawn(async move {
        change_bridge::run(
            store,
            committed,
            tabs_changed,
            voice_model_changes,
            session_sockets,
            &bus,
            shutdown,
        )
        .await;
    })
}

struct TlsServing {
    config: Arc<ServerConfig>,
    tailscale: tls::TailscaleTlsResolver,
    http3: Option<tls::Http3Listener>,
}

async fn serve_router(
    listener: TcpListener,
    tls: Option<TlsServing>,
    router: Router,
    shutdown: CancellationToken,
    handoff_rx: TcpListenerHandoffReceiver,
) {
    match tls {
        Some(TlsServing {
            config,
            tailscale,
            http3,
        }) => {
            tls::serve_with_handoff(
                listener, config, tailscale, router, shutdown, handoff_rx, http3,
            )
            .await;
        }
        None => {
            serve_http_with_handoff(listener, router, shutdown, handoff_rx, "http").await;
        }
    }
}

struct VmBridgeUrls {
    clipboard_base: String,
    mcp: String,
    agentd_ws: String,
}

struct VmBrokers {
    guest_credentials: Arc<GuestCredentials>,
    clipboard: Arc<ClipboardBroker>,
    mcp_auth: Arc<McpTokenBroker>,
    agentd: Arc<AgentdBroker>,
    listener: Option<VmBridgeListener>,
}

fn build_vm_brokers(
    local_addr: SocketAddr,
    tls_enabled: bool,
    data_dir: &Path,
    store: &Arc<SqliteStore>,
    guest_credentials: Arc<GuestCredentials>,
    mcp_signing_key: McpSigningKey,
    prepared_vm_bridge: PreparedVmBridge,
) -> Result<VmBrokers, ServerError> {
    let (bridge_urls, listener) =
        resolve_vm_bridge_urls(local_addr, tls_enabled, data_dir, prepared_vm_bridge)?;
    let credentials_handle = guest_credentials.handle();
    let clipboard = Arc::new(ClipboardBroker::new(
        bridge_urls.clipboard_base,
        credentials_handle.clone(),
    ));
    let mcp_auth = Arc::new(
        McpTokenBroker::new(bridge_urls.mcp, mcp_signing_key, credentials_handle.clone())
            .with_store(Arc::clone(store)),
    );
    let agentd = Arc::new(AgentdBroker::new(bridge_urls.agentd_ws, credentials_handle));
    Ok(VmBrokers {
        guest_credentials,
        clipboard,
        mcp_auth,
        agentd,
        listener,
    })
}

fn resolve_vm_bridge_urls(
    local_addr: SocketAddr,
    tls_enabled: bool,
    data_dir: &Path,
    prepared_vm_bridge: PreparedVmBridge,
) -> Result<(VmBridgeUrls, Option<VmBridgeListener>), ServerError> {
    let clipboard_override = env_non_empty("BEAMSHIFT_CLIPBOARD_BASE_URL");
    let mcp_override = env_non_empty("BEAMSHIFT_MCP_URL");
    let agentd_override = env_non_empty("BEAMSHIFT_AGENTD_URL");
    let needs_default_bridge =
        clipboard_override.is_none() || mcp_override.is_none() || agentd_override.is_none();
    let vm_bridge_listener = if needs_default_bridge && tls_enabled {
        let listener = match prepared_vm_bridge {
            PreparedVmBridge::Prebound(listener) => listener,
            PreparedVmBridge::Inherited(std_listener) => {
                VmBridgeListener::from_std_listener(std_listener).map_err(ServerError::VmBridge)?
            }
            PreparedVmBridge::None => {
                VmBridgeListener::bind(data_dir).map_err(ServerError::VmBridge)?
            }
        };
        Some(listener)
    } else {
        drop(prepared_vm_bridge);
        None
    };
    let port = vm_bridge_listener
        .as_ref()
        .map_or(local_addr.port(), VmBridgeListener::port);
    let urls = VmBridgeUrls {
        clipboard_base: clipboard_override
            .unwrap_or_else(|| format!("http://host.internal:{port}{CLIPBOARD_API_PREFIX}")),
        mcp: mcp_override.unwrap_or_else(|| format!("http://host.internal:{port}{MCP_API_PATH}")),
        agentd_ws: agentd_override
            .unwrap_or_else(|| format!("ws://host.internal:{port}/api/agentd/connect")),
    };
    Ok((urls, vm_bridge_listener))
}

fn resolve_toolchain(args: &Args) -> VmToolchain {
    let mut toolchain = VmToolchain::with_default_nix();
    toolchain.agentic_vm_flake = baked_paths::resolve_vm_flake(args.agentic_vm_flake.clone());
    toolchain.vm_flake_attr = baked_paths::resolve_vm_flake_attr(args.vm_flake_attr.clone());
    toolchain.launcher_bin = args
        .vm_launcher
        .clone()
        .or_else(|| env_path("BEAMSHIFT_VM_LAUNCHER"));
    toolchain.attach_bin = baked_paths::resolve_vm_attach(args.vm_attach.clone());
    toolchain.manager_bin = baked_paths::resolve_vm_manager(args.vm_manager.clone());
    if let Some(nix) = args
        .nix_bin
        .clone()
        .or_else(|| env_path("BEAMSHIFT_NIX_BIN"))
    {
        toolchain.nix_bin = nix;
    }
    toolchain
}

fn watch_shutdown_signal(
    shutdown: CancellationToken,
    shutdown_runner: Arc<OnceLock<Arc<ManagerRunner>>>,
    ignore_hangup: bool,
) -> Result<impl Future<Output = ()>, ServerError> {
    #[cfg(unix)]
    let mut sigterm = signal::unix::signal(signal::unix::SignalKind::terminate())
        .map_err(|source| ServerError::SignalHandler { source })?;
    #[cfg(unix)]
    let mut sighup = ignore_hangup
        .then(|| signal::unix::signal(signal::unix::SignalKind::hangup()))
        .transpose()
        .map_err(|source| ServerError::SignalHandler { source })?;

    let received = async move {
        #[cfg(unix)]
        {
            loop {
                tokio::select! {
                    ctrl_c = signal::ctrl_c() => {
                        if let Err(err) = ctrl_c {
                            error!(%err, "ctrl-c handler failed");
                        }
                        break;
                    }
                    _ = sigterm.recv() => break,
                    Some(()) = async {
                        match sighup.as_mut() {
                            Some(handler) => handler.recv().await,
                            None => std::future::pending().await,
                        }
                    } => {
                        info!("ignoring SIGHUP in background daemon mode");
                    }
                }
            }
        }
        #[cfg(not(unix))]
        {
            drop(ignore_hangup);
            if let Err(err) = signal::ctrl_c().await {
                error!(%err, "ctrl-c handler failed");
            }
        }
    };
    Ok(async move {
        tokio::select! {
            () = received => {
                info!("shutdown signal received");
                if let Some(runner) = shutdown_runner.get() {
                    runner.begin_detach_for_shutdown();
                }
                shutdown.cancel();
            }
            () = shutdown.cancelled() => {}
        }
    })
}

fn vm_toolchain_wire(toolchain: VmToolchain) -> VmToolchainWire {
    VmToolchainWire {
        agentic_vm_flake: toolchain.agentic_vm_flake,
        vm_flake_attr: toolchain.vm_flake_attr,
        launcher_bin: toolchain.launcher_bin,
        attach_bin: toolchain.attach_bin,
        manager_bin: toolchain.manager_bin,
        nix_bin: toolchain.nix_bin,
    }
}

fn env_non_empty(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.trim().is_empty())
}

fn env_path(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(io::stderr().is_terminal())
        .with_writer(io::stderr)
        .init();
}

#[cfg(test)]
mod cli_tests {
    use std::error::Error;

    use clap::Parser;

    use super::{Args, LaunchMode};

    #[test]
    fn defaults_to_detached_daemon_launch_mode() -> Result<(), Box<dyn Error>> {
        let args = Args::try_parse_from(["beamshift-server"])?;
        assert!(!args.foreground);
        assert!(!args.daemon_child);
        assert_eq!(args.launch_mode(), LaunchMode::DetachedLauncher);
        Ok(())
    }

    #[test]
    fn foreground_flag_selects_foreground_mode() -> Result<(), Box<dyn Error>> {
        let args = Args::try_parse_from(["beamshift-server", "--foreground"])?;
        assert!(args.foreground);
        assert!(!args.daemon_child);
        assert_eq!(args.launch_mode(), LaunchMode::Foreground);
        Ok(())
    }

    #[test]
    fn hidden_daemon_child_flag_selects_daemon_child_mode() -> Result<(), Box<dyn Error>> {
        let args = Args::try_parse_from(["beamshift-server", "--daemon-child"])?;
        assert!(!args.foreground);
        assert!(args.daemon_child);
        assert_eq!(args.launch_mode(), LaunchMode::DaemonChild);
        Ok(())
    }

    #[test]
    fn foreground_and_daemon_child_conflict() {
        let parsed = Args::try_parse_from(["beamshift-server", "--foreground", "--daemon-child"]);
        assert!(parsed.is_err());
    }

    #[test]
    fn hidden_handoff_socket_flag_selects_handoff_child_mode() -> Result<(), Box<dyn Error>> {
        let args = Args::try_parse_from([
            "beamshift-server",
            "--handoff-socket",
            "/tmp/beamshift-handoff.sock",
        ])?;
        assert_eq!(args.launch_mode(), LaunchMode::HandoffChild);
        assert!(
            Args::try_parse_from([
                "beamshift-server",
                "--foreground",
                "--handoff-socket",
                "/tmp/a.sock"
            ])
            .is_err()
        );
        assert!(
            Args::try_parse_from([
                "beamshift-server",
                "--daemon-child",
                "--handoff-socket",
                "/tmp/a.sock"
            ])
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn listener_reuse_matches_omitted_ephemeral_and_exact_bind_addresses() {
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};

        let old_bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
        let old_bound = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 41_234);
        assert!(super::can_reuse_inherited_http_listener(
            None, old_bind, old_bound
        ));
        assert!(super::can_reuse_inherited_http_listener(
            Some(old_bind),
            old_bind,
            old_bound
        ));
        assert!(super::can_reuse_inherited_http_listener(
            Some(old_bound),
            old_bind,
            old_bound
        ));
        assert!(!super::can_reuse_inherited_http_listener(
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9999)),
            old_bind,
            old_bound
        ));
        assert!(!super::can_reuse_inherited_http_listener(
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)),
            old_bind,
            old_bound
        ));
    }
}
