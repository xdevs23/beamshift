// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod access_api;
#[cfg(test)]
mod access_api_tests;
#[cfg(test)]
mod access_enforcement_tests;
mod agentd_bridge;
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
mod board_notifier;
mod board_relations_api;
mod board_requests_api;
mod board_snippets_api;
mod bus;
mod change_bridge;
mod clipboard;
mod clock;
mod daemon_events;
mod dashboard;
mod draft_storage;
mod error;
mod file_share;
mod files_api;
mod fs_browse;
mod git_repos;
mod guest_credentials;
mod harness_consent_api;
mod harness_policy;
mod headless_sessions_api;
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
mod opening_tabs;
mod routes;
mod scheduler;
mod schedules_api;
mod scratch;
mod scratch_cleanup;
mod session_git;
mod session_git_api;
mod session_sockets;
mod staged_attachment_store;
mod subagent_api;
mod subagent_manager;
mod supervision_api;
mod tab_launch;
mod tcp_listener;
mod term_ws;
mod terminal_import_api;
mod title_generator;
mod title_settings_api;
mod vm_bridge;
mod vm_files;
mod vms;
mod voice_api;
mod voice_ws;
mod worktrees_api;
mod ws;

use std::env;
use std::ffi::OsString;
use std::future::Future;
use std::io::{self, IsTerminal};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{self, ExitCode};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::Router;
use beamshift_core::change::ChangeBus;
use beamshift_core::manager_catalog::ManagerCatalogStore;
use beamshift_core::store::{Database, StoreStatus};
use beamshift_daemon_protocol::client::{DaemonClient, DaemonClientError, resolve_daemon_bin};
use beamshift_daemon_protocol::protocol::VmToolchainWire;
use beamshift_daemon_protocol::run_dir::default_data_dir;
use beamshift_guest_wire::{CLIPBOARD_API_PREFIX, MCP_API_PATH};
use beamshift_harness::HarnessManifest;
use beamshift_isolated_vm::VmToolchain;
use beamshift_ledger::reactivity::DeferSignal;
use beamshift_server::control::{
    ControlRuntime, ControlRuntimeConfig, ControlServer, ServerLock, ServerRunDirectory,
    format_startup_summary, spawn_detached_server, write_readiness_announcement,
};
use beamshift_server::{private_files, tls};
use beamshift_store::SqliteStore;
use beamshift_voice::VoiceRuntime;
use clap::Parser;
use rustls::ServerConfig;
use tokio::net::TcpListener;
use tokio::signal;
use tokio::sync::{Mutex, Notify};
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
use guest_credentials::GuestCredentials;
use harness_policy::HarnessPolicy;
use local_attachments::LocalAttachmentStore;
use manager_attachments::ManagerAttachmentStore;
use manager_runner::{BackgroundWorkController, ManagerRunner, ManagerRunnerConfig};
use manager_vm::{CatalogRefreshError, ManagerVmPool, ManagerVmPoolConfig};
use mcp_auth::{McpTokenBroker, load_or_create_signing_key};
use opening_tabs::OpeningTabs;
use routes::{ServerContext, build_router};
use scheduler::{Scheduler, SchedulerConfig, SystemScheduleClock};
use scratch_cleanup::ScratchCleanup;
use session_sockets::ActiveSessionSockets;
use staged_attachment_store::{DEFAULT_STAGED_ATTACHMENT_TTL, STAGED_ATTACHMENT_CLEANUP_INTERVAL};
use subagent_manager::{SubagentManager, SubagentManagerConfig};
use tcp_listener::bind_tcp_listener;
use title_generator::{AgentdTitleDeriver, TitleGenerator, TitleGeneratorConfig};
use vm_bridge::VmBridgeListener;
use vm_files::VmFileBroker;

fn default_bind_addr() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], beamshift_server::DEFAULT_SERVER_PORT))
}

#[derive(Debug, Parser)]
#[command(name = "beamshift-server", version)]
struct Args {
    #[arg(long, default_value_t = default_bind_addr())]
    bind: SocketAddr,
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaunchMode {
    DetachedLauncher,
    DaemonChild,
    Foreground,
}

impl Args {
    const fn launch_mode(&self) -> LaunchMode {
        if self.foreground {
            LaunchMode::Foreground
        } else if self.daemon_child {
            LaunchMode::DaemonChild
        } else {
            LaunchMode::DetachedLauncher
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    let launch_mode = args.launch_mode();
    if launch_mode == LaunchMode::DetachedLauncher {
        let data_dir = args.data_dir.clone().unwrap_or_else(default_data_dir);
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
    init_tracing();
    match run(args, launch_mode).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            error!(%err, "beamshift-server exited with error");
            ExitCode::FAILURE
        }
    }
}

struct RuntimePaths {
    toolchain: VmToolchain,
    daemon_bin: PathBuf,
    data_dir: PathBuf,
    fonts_dir: Option<PathBuf>,
}

fn resolve_runtime_paths(args: &Args) -> RuntimePaths {
    RuntimePaths {
        toolchain: resolve_toolchain(args),
        daemon_bin: resolve_daemon_bin(
            args.daemon_bin
                .clone()
                .or_else(|| env_path("BEAMSHIFT_DAEMON_BIN")),
        ),
        data_dir: args.data_dir.clone().unwrap_or_else(default_data_dir),
        fonts_dir: args.fonts_dir.clone().or_else(default_fonts_dir),
    }
}

async fn run(args: Args, launch_mode: LaunchMode) -> Result<(), ServerError> {
    let paths = resolve_runtime_paths(&args);
    let run_dir = ServerRunDirectory::new(&paths.data_dir);
    let server_lock = ServerLock::acquire(&run_dir).map_err(ServerError::ControlSocket)?;
    let control_socket = server_lock
        .bind_control_socket()
        .map_err(ServerError::ControlSocket)?;
    let tailscale_socket = tls::resolve_tailscale_socket(args.tailscale_socket.as_deref());
    let (listener, local_addr) = bind_tcp_listener(args.bind).await?;
    let tls_config = args
        .tls
        .then(|| {
            tls::prepare_server_config(&paths.data_dir, args.bind.ip()).map_err(ServerError::Tls)
        })
        .transpose()?;

    let store = Arc::new(SqliteStore::open(&paths.data_dir).map_err(ServerError::Store)?);
    let harness_manifest =
        HarnessManifest::load_from_env().map_err(ServerError::HarnessManifest)?;
    let harness_layer = Arc::new(
        beamshift_harnesses::load_harness_layer(harness_manifest)
            .map_err(ServerError::HarnessLayer)?,
    );
    let harnesses = Arc::new(HarnessPolicy::new(harness_layer));
    let status = store.status().map_err(ServerError::Store)?;
    let (bus, tabs_changed) = ChangeHub::new();
    let bus = Arc::new(bus);

    let brokers =
        init_vm_brokers(local_addr, tls_config.is_some(), &paths.data_dir, &store).await?;
    let vm_bridge_addr = brokers.listener.as_ref().map(VmBridgeListener::address);
    let started_at_ms = clock::current_unix_millis();
    let shutdown = CancellationToken::new();
    let shutdown_runner = Arc::new(OnceLock::<Arc<ManagerRunner>>::new());
    let shutdown_watcher = match watch_shutdown_signal(
        shutdown.clone(),
        Arc::clone(&shutdown_runner),
        launch_mode == LaunchMode::DaemonChild,
    ) {
        Ok(fut) => tokio::spawn(fut),
        Err(err) => {
            brokers.guest_credentials.shutdown().await;
            return Err(err);
        }
    };
    let Some((context, tasks)) = initialize_runtime(StartupRuntimeInputs {
        paths,
        store,
        harnesses,
        bus,
        tabs_changed,
        brokers,
        tls_enabled: tls_config.is_some(),
        shutdown,
        shutdown_runner,
        shutdown_watcher,
    })
    .await?
    else {
        return Ok(());
    };
    let control_runtime = build_control_runtime(ControlRuntimeInputs {
        context: &context,
        started_at_ms,
        bind_addr: args.bind,
        bound_addr: local_addr,
        vm_bridge_addr,
        tls_enabled: tls_config.is_some(),
        tailscale_socket: tailscale_socket.path.clone(),
        control_socket_path: control_socket.path().to_path_buf(),
        log_path: run_dir.log_path(),
    });
    let control_server = ControlServer::spawn(control_socket, Arc::clone(&control_runtime));
    serve_and_shutdown(
        listener,
        local_addr,
        tls_config,
        tailscale_socket,
        &context,
        status,
        ServeLifecycle {
            launch_mode,
            control_runtime,
            control_server,
            server_lock,
            tasks,
        },
    )
    .await
}

struct ControlRuntimeInputs<'a> {
    context: &'a Arc<ServerContext>,
    started_at_ms: i64,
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
    Arc::new(ControlRuntime::new(ControlRuntimeConfig {
        pid: process::id(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        web_assets_hash: assets::web_assets_hash().to_owned(),
        components: beamshift_server::build_info::component_versions(),
        running_daemon_hash: Some(Arc::new(move || daemon_for_status.daemon_build_hash())),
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
    }))
}

struct StartupRuntimeInputs {
    paths: RuntimePaths,
    store: Arc<SqliteStore>,
    harnesses: Arc<HarnessPolicy>,
    bus: Arc<ChangeHub>,
    tabs_changed: DeferSignal,
    brokers: VmBrokers,
    tls_enabled: bool,
    shutdown: CancellationToken,
    shutdown_runner: Arc<OnceLock<Arc<ManagerRunner>>>,
    shutdown_watcher: task::JoinHandle<()>,
}

async fn initialize_runtime(
    inputs: StartupRuntimeInputs,
) -> Result<Option<(Arc<ServerContext>, BackgroundTasks)>, ServerError> {
    let StartupRuntimeInputs {
        paths,
        store,
        harnesses,
        bus,
        tabs_changed,
        brokers,
        tls_enabled,
        shutdown,
        shutdown_runner,
        shutdown_watcher,
    } = inputs;
    let boot_id = Uuid::new_v4().to_string();
    let ConnectedRuntimeDaemon {
        state: connected,
        daemon_event_relay,
        shutdown_watcher,
    } = connect_runtime_daemon(
        &paths,
        &boot_id,
        &store,
        &bus,
        &brokers,
        &shutdown,
        shutdown_watcher,
    )
    .await?;
    let host_command_tasks = TaskTracker::new();
    let dashboard = Arc::new(DashboardHub::new());
    dashboard.start_background_vitals(&shutdown);
    let schedule_notify = Arc::new(Notify::new());
    let board_notify = Arc::new(Notify::new());
    let Some((manager_runtime, daemon_event_relay, shutdown_watcher)) = init_manager_or_cleanup(
        ManagerStartupInputs {
            data_dir: paths.data_dir.clone(),
            toolchain: paths.toolchain,
            store: &store,
            harnesses: &harnesses,
            bus: &bus,
            brokers: &brokers,
            dashboard: &dashboard,
            schedule_notify: &schedule_notify,
            board_notify: &board_notify,
            shutdown: &shutdown,
            shutdown_runner: &shutdown_runner,
        },
        daemon_event_relay,
        shutdown_watcher,
    )
    .await?
    else {
        return Ok(None);
    };
    let (context, manager_tasks, vm_bridge_listener) =
        build_server_context(ServerContextBuildInputs {
            data_dir: paths.data_dir,
            fonts_dir: paths.fonts_dir,
            store,
            harnesses,
            connected,
            host_command_tasks: host_command_tasks.clone(),
            bus,
            schedule_notify,
            board_notify,
            brokers,
            manager_runtime,
            dashboard,
            tls_enabled,
            boot_id,
            shutdown,
        });
    let tasks = start_background_tasks(
        &context,
        BackgroundTaskInputs {
            daemon_event_relay,
            tabs_changed,
            manager_tasks,
            vm_bridge_listener,
            shutdown_watcher,
            host_command_tasks,
        },
    );
    Ok(Some((context, tasks)))
}

struct ServerContextBuildInputs {
    data_dir: PathBuf,
    fonts_dir: Option<PathBuf>,
    store: Arc<SqliteStore>,
    harnesses: Arc<HarnessPolicy>,
    connected: ConnectedDaemonState,
    host_command_tasks: TaskTracker,
    bus: Arc<ChangeHub>,
    schedule_notify: Arc<Notify>,
    board_notify: Arc<Notify>,
    brokers: VmBrokers,
    manager_runtime: ManagerRuntime,
    dashboard: Arc<DashboardHub>,
    tls_enabled: bool,
    boot_id: String,
    shutdown: CancellationToken,
}

fn build_server_context(
    inputs: ServerContextBuildInputs,
) -> (
    Arc<ServerContext>,
    ManagerBackgroundTasks,
    Option<VmBridgeListener>,
) {
    let host_tls = Arc::new(tls::TailscaleTlsState::new(
        Arc::clone(&inputs.bus) as Arc<dyn ChangeBus>
    ));
    let manager_tasks = inputs.manager_runtime.tasks;
    let vm_bridge_listener = inputs.brokers.listener;
    let context = Arc::new(ServerContext {
        voice: Arc::new(VoiceRuntime::new(&inputs.data_dir)),
        data_dir: inputs.data_dir,
        store: inputs.store,
        harnesses: inputs.harnesses,
        daemon: inputs.connected.daemon,
        vm_attach_lock: Arc::new(Mutex::new(())),
        project_lifecycle_lock: Arc::new(Mutex::new(())),
        git_sync_locks: Arc::new(session_git::SessionGitSyncLocks::default()),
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
        tls_enabled: inputs.tls_enabled,
        boot_id: inputs.boot_id,
        shutdown: inputs.shutdown,
    });
    (context, manager_tasks, vm_bridge_listener)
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
    shutdown_watcher: task::JoinHandle<()>,
}

async fn connect_runtime_daemon(
    paths: &RuntimePaths,
    boot_id: &str,
    store: &Arc<SqliteStore>,
    bus: &Arc<ChangeHub>,
    brokers: &VmBrokers,
    shutdown: &CancellationToken,
    shutdown_watcher: task::JoinHandle<()>,
) -> Result<ConnectedRuntimeDaemon, ServerError> {
    let scratch_cleanup = Arc::new(ScratchCleanup::new(Arc::clone(store)));
    let (local_attachments, manager_attachments, board_attachments, shutdown_watcher) =
        open_attachments_or_cancel(
            &paths.data_dir,
            &brokers.guest_credentials,
            shutdown,
            shutdown_watcher,
        )
        .await?;
    manager_attachments
        .reconcile_startup(DEFAULT_STAGED_ATTACHMENT_TTL)
        .await;
    board_attachments
        .reconcile_startup(DEFAULT_STAGED_ATTACHMENT_TTL)
        .await;
    let opening_tabs = Arc::new(OpeningTabs::default());
    let host_command_conclusions = Arc::new(Mutex::new(()));
    let daemon_handler = DaemonEventHandler::new(DaemonEventHandlerConfig {
        server_id: boot_id.to_owned(),
        store: Arc::clone(store),
        clipboard: Arc::clone(&brokers.clipboard),
        mcp_auth: Arc::clone(&brokers.mcp_auth),
        agentd: Arc::clone(&brokers.agentd),
        scratch_cleanup: Arc::clone(&scratch_cleanup),
        local_attachments: Arc::clone(&local_attachments),
        opening_tabs: Arc::clone(&opening_tabs),
        bus: Arc::clone(bus),
        host_command_conclusions: Arc::clone(&host_command_conclusions),
    });
    let (daemon, daemon_event_relay, shutdown_watcher) = connect_daemon_or_cancel(
        paths.data_dir.clone(),
        paths.daemon_bin.clone(),
        paths.toolchain.clone(),
        daemon_handler,
        &brokers.guest_credentials,
        shutdown,
        shutdown_watcher,
    )
    .await?;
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
        shutdown_watcher,
    })
}

type ConnectedDaemon = (
    Arc<DaemonClient>,
    task::JoinHandle<()>,
    task::JoinHandle<()>,
);

async fn open_attachments_or_cancel(
    data_dir: &Path,
    guest_credentials: &GuestCredentials,
    shutdown: &CancellationToken,
    shutdown_watcher: task::JoinHandle<()>,
) -> Result<
    (
        Arc<LocalAttachmentStore>,
        Arc<ManagerAttachmentStore>,
        Arc<BoardAttachmentStore>,
        task::JoinHandle<()>,
    ),
    ServerError,
> {
    let opened = LocalAttachmentStore::open(data_dir.join("uploads"))
        .map_err(ServerError::Attachments)
        .and_then(|local| {
            ManagerAttachmentStore::open_under_data_dir(data_dir)
                .map_err(ServerError::ManagerAttachments)
                .and_then(|manager| {
                    BoardAttachmentStore::open_under_data_dir(data_dir)
                        .map_err(ServerError::BoardAttachments)
                        .map(|board| (Arc::new(local), Arc::new(manager), Arc::new(board)))
                })
        });
    match opened {
        Ok((local, manager, board)) => Ok((local, manager, board, shutdown_watcher)),
        Err(err) => {
            shutdown.cancel();
            guest_credentials.shutdown().await;
            join_background_task(shutdown_watcher, "shutdown signal watcher").await;
            Err(err)
        }
    }
}

async fn connect_daemon_or_cancel(
    data_dir: PathBuf,
    daemon_bin: PathBuf,
    toolchain: VmToolchain,
    handler: DaemonEventHandler,
    guest_credentials: &GuestCredentials,
    shutdown: &CancellationToken,
    shutdown_watcher: task::JoinHandle<()>,
) -> Result<ConnectedDaemon, ServerError> {
    let connecting =
        DaemonClient::connect_or_spawn(data_dir, daemon_bin, vm_toolchain_wire(toolchain));
    match connect_daemon(connecting, handler, shutdown.clone()).await {
        Ok((daemon, relay)) => Ok((daemon, relay, shutdown_watcher)),
        Err(err) => {
            shutdown.cancel();
            guest_credentials.shutdown().await;
            join_background_task(shutdown_watcher, "shutdown signal watcher").await;
            Err(err)
        }
    }
}

struct ManagerStartupInputs<'a> {
    data_dir: PathBuf,
    toolchain: VmToolchain,
    store: &'a Arc<SqliteStore>,
    harnesses: &'a Arc<HarnessPolicy>,
    bus: &'a Arc<ChangeHub>,
    brokers: &'a VmBrokers,
    dashboard: &'a Arc<DashboardHub>,
    schedule_notify: &'a Arc<Notify>,
    board_notify: &'a Arc<Notify>,
    shutdown: &'a CancellationToken,
    shutdown_runner: &'a Arc<OnceLock<Arc<ManagerRunner>>>,
}

type StartedManager = (ManagerRuntime, task::JoinHandle<()>, task::JoinHandle<()>);

async fn init_manager_or_cleanup(
    inputs: ManagerStartupInputs<'_>,
    daemon_event_relay: task::JoinHandle<()>,
    shutdown_watcher: task::JoinHandle<()>,
) -> Result<Option<StartedManager>, ServerError> {
    let shutdown = inputs.shutdown;
    let brokers = inputs.brokers;
    let dashboard = inputs.dashboard;
    let outcome = start_manager_runtime(inputs).await;
    match outcome {
        Ok(Some(runtime)) => Ok(Some((runtime, daemon_event_relay, shutdown_watcher))),
        Ok(None) => {
            cleanup_interrupted_startup(
                shutdown,
                brokers,
                dashboard,
                daemon_event_relay,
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
    shutdown_watcher: task::JoinHandle<()>,
) {
    shutdown.cancel();
    brokers.agentd.shutdown();
    dashboard.shutdown().await;
    join_background_task(daemon_event_relay, "terminal daemon event").await;
    brokers.guest_credentials.shutdown().await;
    join_background_task(shutdown_watcher, "shutdown signal watcher").await;
}

struct BackgroundTaskInputs {
    daemon_event_relay: task::JoinHandle<()>,
    tabs_changed: DeferSignal,
    manager_tasks: ManagerBackgroundTasks,
    vm_bridge_listener: Option<VmBridgeListener>,
    shutdown_watcher: task::JoinHandle<()>,
    host_command_tasks: TaskTracker,
}

fn start_background_tasks(
    context: &Arc<ServerContext>,
    inputs: BackgroundTaskInputs,
) -> BackgroundTasks {
    context
        .dashboard
        .start_snapshot_maintainer(Arc::clone(context));
    let shutdown = context.shutdown.clone();
    let change_bridge = spawn_change_bridge(
        &context.store,
        inputs.tabs_changed,
        &context.voice,
        Arc::clone(&context.session_sockets),
        Arc::clone(&context.bus),
        shutdown.clone(),
    );
    let voice_reaper = context.voice.spawn_idle_reaper(shutdown.clone());
    let scheduler_loop = Scheduler::new(SchedulerConfig {
        store: Arc::clone(&context.store),
        harnesses: Arc::clone(&context.harnesses),
        project_lifecycle_lock: Arc::clone(&context.project_lifecycle_lock),
        manager_runner: Arc::clone(&context.manager_runner),
        bus: Arc::clone(&context.bus),
        schedule_notify: Arc::clone(&context.schedule_notify),
        shutdown: shutdown.clone(),
        clock: Arc::new(SystemScheduleClock),
    })
    .spawn();
    let board_notifier_loop = BoardNotifier::new(BoardNotifierConfig {
        store: Arc::clone(&context.store),
        manager_runner: Arc::clone(&context.manager_runner),
        bus: Arc::clone(&context.bus),
        board_notify: Arc::clone(&context.board_notify),
        shutdown: shutdown.clone(),
        debounce: Duration::from_millis(board_events_api::DEFAULT_DEBOUNCE_MS),
    })
    .spawn();
    let subagent_notification_loop = context.subagents.spawn_notification_flusher();
    let title_generator_loop = context.title_generator.spawn();
    let staged_attachment_reaper = spawn_staged_attachment_reaper(
        Arc::clone(&context.manager_attachments),
        Arc::clone(&context.board_attachments),
        shutdown.clone(),
    );
    BackgroundTasks {
        daemon_event_relay: inputs.daemon_event_relay,
        change_bridge,
        voice_reaper,
        scheduler_loop,
        board_notifier_loop,
        subagent_notification_loop,
        title_generator_loop,
        staged_attachment_reaper,
        manager_hostdo_deny: inputs.manager_tasks.hostdo_deny,
        manager_pressure_evictor: inputs.manager_tasks.pressure_evictor,
        manager_runner_loop: inputs.manager_tasks.runner_loop,
        vm_bridge_server: inputs
            .vm_bridge_listener
            .map(|bridge| bridge.spawn(Arc::clone(context), shutdown)),
        startup_catalog_refresh: spawn_initial_catalog_refresh(
            &context.store,
            &context.harnesses,
            &context.manager_vms,
        ),
        shutdown_watcher: inputs.shutdown_watcher,
        host_command_tasks: inputs.host_command_tasks,
    }
}

struct ManagerBackgroundTasks {
    hostdo_deny: task::JoinHandle<()>,
    pressure_evictor: task::JoinHandle<()>,
    runner_loop: task::JoinHandle<()>,
}

struct ManagerRuntime {
    pool: Arc<ManagerVmPool>,
    runner: Arc<ManagerRunner>,
    subagents: Arc<SubagentManager>,
    title_generator: Arc<TitleGenerator>,
    tasks: ManagerBackgroundTasks,
}

async fn start_manager_runtime(
    inputs: ManagerStartupInputs<'_>,
) -> Result<Option<ManagerRuntime>, ServerError> {
    let ManagerStartupInputs {
        data_dir,
        toolchain,
        store,
        harnesses,
        bus,
        brokers,
        dashboard,
        schedule_notify,
        board_notify,
        shutdown,
        shutdown_runner,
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
    let title_deriver = Arc::new(AgentdTitleDeriver::new(
        Arc::clone(store),
        Arc::clone(&brokers.agentd),
        Arc::clone(&pool),
        Arc::clone(&runner),
    ));
    let title_generator = TitleGenerator::new(TitleGeneratorConfig {
        store: Arc::clone(store),
        harnesses: Arc::clone(harnesses),
        bus: Arc::clone(bus),
        deriver: title_deriver,
        shutdown: shutdown.clone(),
    });
    pool.reconcile_startup().await;
    if shutdown.is_cancelled() {
        return Ok(None);
    }
    runner.recover_interrupted_conversations().await;
    subagents.recover_on_startup().await;
    if shutdown.is_cancelled() {
        return Ok(None);
    }
    runner.unlatch();
    let hostdo_deny = pool
        .spawn_hostdo_deny_socket()
        .map_err(ServerError::ManagerVm)?;
    let pressure_evictor = pool.spawn_pressure_evictor();
    let runner_loop = runner.spawn_loop(wake_rx);
    Ok(Some(ManagerRuntime {
        pool,
        runner,
        subagents,
        title_generator,
        tasks: ManagerBackgroundTasks {
            hostdo_deny,
            pressure_evictor,
            runner_loop,
        },
    }))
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
    server_lock: ServerLock,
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
        tasks,
    } = lifecycle;
    let router = build_router(Arc::clone(context));
    log_server_listening(local_addr, tls_config.is_some(), &context.store, status);
    if launch_mode == LaunchMode::DaemonChild {
        let ready = control_runtime.build_ready().await;
        if let Err(err) = write_readiness_announcement(&ready) {
            context.manager_runner.begin_detach_for_shutdown();
            context.shutdown.cancel();
            shutdown_background_tasks(context, tasks, control_server).await;
            drop(server_lock);
            return Err(ServerError::DaemonLaunch(err));
        }
    }
    let serve_result = serve_router(
        listener,
        tls_config,
        tailscale_socket,
        Arc::clone(&context.host_tls),
        router,
        context.shutdown.clone(),
    )
    .await;
    context.manager_runner.begin_detach_for_shutdown();
    context.shutdown.cancel();
    shutdown_background_tasks(context, tasks, control_server).await;
    drop(server_lock);
    serve_result
}

struct BackgroundTasks {
    daemon_event_relay: task::JoinHandle<()>,
    change_bridge: task::JoinHandle<()>,
    voice_reaper: task::JoinHandle<()>,
    scheduler_loop: task::JoinHandle<()>,
    board_notifier_loop: task::JoinHandle<()>,
    subagent_notification_loop: task::JoinHandle<()>,
    title_generator_loop: task::JoinHandle<()>,
    staged_attachment_reaper: task::JoinHandle<()>,
    manager_hostdo_deny: task::JoinHandle<()>,
    manager_pressure_evictor: task::JoinHandle<()>,
    manager_runner_loop: task::JoinHandle<()>,
    vm_bridge_server: Option<task::JoinHandle<()>>,
    startup_catalog_refresh: Option<task::JoinHandle<()>>,
    shutdown_watcher: task::JoinHandle<()>,
    host_command_tasks: TaskTracker,
}

async fn shutdown_background_tasks(
    context: &ServerContext,
    tasks: BackgroundTasks,
    control_server: task::JoinHandle<()>,
) {
    join_background_task(control_server, "control socket server").await;
    context.clipboard.clear_pending();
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
    context.manager_runner.detach_for_shutdown().await;
    context.manager_vms.detach_for_shutdown().await;
    context.agentd.shutdown();
    context.dashboard.shutdown().await;
    context.vm_files.shutdown().await;
    join_background_task(tasks.daemon_event_relay, "terminal daemon event").await;
    join_background_task(tasks.change_bridge, "change bridge").await;
    join_background_task(tasks.voice_reaper, "voice recognizer reaper").await;
    join_background_task(tasks.manager_runner_loop, "manager runner loop").await;
    join_background_task(tasks.manager_hostdo_deny, "manager hostdo deny socket").await;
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

async fn connect_daemon(
    connecting: impl Future<Output = Result<DaemonClient, DaemonClientError>>,
    handler: DaemonEventHandler,
    shutdown: CancellationToken,
) -> Result<(Arc<DaemonClient>, task::JoinHandle<()>), ServerError> {
    let daemon = Arc::new(connecting.await.map_err(ServerError::Daemon)?);
    let events = handler.attach(&daemon).await.map_err(ServerError::Daemon)?;
    let relay = tokio::spawn(handler.run(Arc::clone(&daemon), events, shutdown));
    Ok((daemon, relay))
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

async fn serve_router(
    listener: TcpListener,
    tls_config: Option<Arc<ServerConfig>>,
    tailscale_socket: tls::TailscaleSocketConfig,
    host_tls: Arc<tls::TailscaleTlsState>,
    router: Router,
    shutdown: CancellationToken,
) -> Result<(), ServerError> {
    match tls_config {
        Some(config) => {
            let tailscale =
                tls::TailscaleTlsResolver::new(tailscale_socket, host_tls, shutdown.clone());
            tls::serve(listener, config, tailscale, router, shutdown).await;
            Ok(())
        }
        None => axum::serve(listener, router)
            .with_graceful_shutdown(shutdown.cancelled_owned())
            .await
            .map_err(|source| ServerError::Serve { source }),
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

async fn init_vm_brokers(
    local_addr: SocketAddr,
    tls_enabled: bool,
    data_dir: &Path,
    store: &Arc<SqliteStore>,
) -> Result<VmBrokers, ServerError> {
    let (bridge_urls, listener) = resolve_vm_bridge_urls(local_addr, tls_enabled, data_dir)?;
    let guest_credentials = Arc::new(
        GuestCredentials::start(data_dir.join("guest-credentials"))
            .await
            .map_err(ServerError::GuestCredentials)?,
    );
    let mcp_signing_key = match load_or_create_signing_key(data_dir) {
        Ok(key) => key,
        Err(err) => {
            guest_credentials.shutdown().await;
            return Err(ServerError::McpAuth(err));
        }
    };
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
) -> Result<(VmBridgeUrls, Option<VmBridgeListener>), ServerError> {
    let clipboard_override = env_non_empty("BEAMSHIFT_CLIPBOARD_BASE_URL");
    let mcp_override = env_non_empty("BEAMSHIFT_MCP_URL");
    let agentd_override = env_non_empty("BEAMSHIFT_AGENTD_URL");
    let needs_default_bridge =
        clipboard_override.is_none() || mcp_override.is_none() || agentd_override.is_none();
    let vm_bridge_listener = if needs_default_bridge && tls_enabled {
        Some(VmBridgeListener::bind(data_dir).map_err(ServerError::VmBridge)?)
    } else {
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
    toolchain.agentic_vm_flake = args
        .agentic_vm_flake
        .clone()
        .or_else(|| env_non_empty("BEAMSHIFT_AGENTIC_VM_FLAKE"));
    toolchain.vm_flake_attr = args
        .vm_flake_attr
        .clone()
        .or_else(|| env_non_empty("BEAMSHIFT_VM_FLAKE_ATTR"));
    toolchain.launcher_bin = args
        .vm_launcher
        .clone()
        .or_else(|| env_path("BEAMSHIFT_VM_LAUNCHER"));
    toolchain.attach_bin = args
        .vm_attach
        .clone()
        .or_else(|| env_path("BEAMSHIFT_VM_ATTACH"));
    toolchain.manager_bin = args
        .vm_manager
        .clone()
        .or_else(|| env_path("BEAMSHIFT_VM_MANAGER"));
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

fn default_fonts_dir() -> Option<PathBuf> {
    env_path("BEAMSHIFT_FONTS_DIR").filter(|path| path.is_dir())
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
}
