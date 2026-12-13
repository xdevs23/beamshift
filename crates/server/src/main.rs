// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod api;
mod assets;
mod attachment_name;
mod attachments_api;
mod auth;
mod board_api;
mod board_comments_api;
mod board_drafts_api;
mod board_relations_api;
mod board_requests_api;
mod board_snippets_api;
mod bus;
mod change_bridge;
mod clipboard;
mod daemon_events;
mod dashboard;
mod draft_storage;
mod error;
mod file_share;
mod files_api;
mod fs_browse;
mod git_repos;
mod hostdo_api;
mod hostdo_reconcile;
mod http_ranges;
mod local_attachments;
mod manager_api;
mod manager_catalog;
mod manager_records;
mod mcp_auth;
mod mcp_server;
mod mcp_tools;
mod opening_tabs;
mod private_files;
mod routes;
mod scratch;
mod scratch_cleanup;
mod tab_launch;
mod tcp_listener;
mod term_ws;
mod tls;
mod vm_bridge;
mod vm_files;
mod vms;
mod voice_api;
mod voice_ws;
mod worktrees_api;
mod ws;

use std::env;
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use axum::Router;
use beamshift_core::store::{Database, StoreStatus};
use beamshift_daemon::client::{DaemonClient, DaemonClientError, resolve_daemon_bin};
use beamshift_daemon::run_dir::default_data_dir;
use beamshift_ledger::reactivity::DeferSignal;
use beamshift_pty::VmToolchain;
use beamshift_store::SqliteStore;
use beamshift_voice::VoiceRuntime;
use clap::Parser;
use rustls::ServerConfig;
use tokio::net::TcpListener;
use tokio::signal;
use tokio::sync::Mutex;
use tokio::task;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{error, info};
use tracing_subscriber::EnvFilter;
use uuid::Uuid;

use bus::ChangeHub;
use clipboard::ClipboardBroker;
use daemon_events::DaemonEventHandler;
use dashboard::DashboardHub;
use error::ServerError;
use file_share::FileShareBroker;
use local_attachments::LocalAttachmentStore;
use mcp_auth::{McpTokenBroker, load_or_create_signing_key};
use opening_tabs::OpeningTabs;
use routes::{ServerContext, build_router};
use scratch_cleanup::ScratchCleanup;
use tcp_listener::bind_tcp_listener;
use vm_bridge::VmBridgeListener;
use vm_files::VmFileBroker;

#[derive(Debug, Parser)]
#[command(name = "beamshift-server", version)]
struct Args {
    #[arg(long, default_value = "127.0.0.1:8787")]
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
}

#[tokio::main]
async fn main() -> ExitCode {
    init_tracing();
    let args = Args::parse();
    match run(args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            error!(%err, "beamshift-server exited with error");
            ExitCode::FAILURE
        }
    }
}

async fn run(args: Args) -> Result<(), ServerError> {
    let toolchain = resolve_toolchain(&args);
    let daemon_bin =
        resolve_daemon_bin(args.daemon_bin.or_else(|| env_path("BEAMSHIFT_DAEMON_BIN")));
    let data_dir = args.data_dir.unwrap_or_else(default_data_dir);
    let fonts_dir = args.fonts_dir.or_else(default_fonts_dir);

    let (listener, local_addr) = bind_tcp_listener(args.bind).await?;
    let tls_config = args
        .tls
        .then(|| tls::prepare_server_config(&data_dir, args.bind.ip()).map_err(ServerError::Tls))
        .transpose()?;

    let store = Arc::new(SqliteStore::open(&data_dir).map_err(ServerError::Store)?);
    let status = store.status().map_err(ServerError::Store)?;
    let (bus, tabs_changed) = ChangeHub::new();
    let bus = Arc::new(bus);

    let (clipboard, mcp_auth, vm_bridge_listener) =
        init_vm_brokers(local_addr, tls_config.is_some(), &data_dir).await?;
    let scratch_cleanup = Arc::new(ScratchCleanup::new(Arc::clone(&store)));
    let local_attachments = Arc::new(
        LocalAttachmentStore::open(data_dir.join("uploads")).map_err(ServerError::Attachments)?,
    );
    let opening_tabs = Arc::new(OpeningTabs::default());
    let boot_id = Uuid::new_v4().to_string();
    let shutdown = CancellationToken::new();
    let host_command_conclusions = Arc::new(Mutex::new(()));
    let (daemon, daemon_event_relay) = connect_daemon(
        DaemonClient::connect_or_spawn(data_dir.clone(), daemon_bin, toolchain),
        DaemonEventHandler {
            server_id: boot_id.clone(),
            store: Arc::clone(&store),
            clipboard: Arc::clone(&clipboard),
            mcp_auth: Arc::clone(&mcp_auth),
            scratch_cleanup: Arc::clone(&scratch_cleanup),
            local_attachments: Arc::clone(&local_attachments),
            opening_tabs: Arc::clone(&opening_tabs),
            bus: Arc::clone(&bus),
            host_command_conclusions: Arc::clone(&host_command_conclusions),
        },
        shutdown.clone(),
    )
    .await?;
    let shutdown_watcher = tokio::spawn(watch_shutdown_signal(shutdown.clone())?);
    let voice = Arc::new(VoiceRuntime::new(&data_dir));
    let change_bridge = spawn_change_bridge(
        &store,
        tabs_changed,
        &voice,
        Arc::clone(&bus),
        shutdown.clone(),
    );
    let voice_reaper = voice.spawn_idle_reaper(shutdown.clone());

    let host_command_tasks = TaskTracker::new();
    let dashboard = Arc::new(DashboardHub::new());
    dashboard.start_background_vitals(&shutdown);
    let context = Arc::new(ServerContext {
        data_dir,
        store: Arc::clone(&store),
        daemon,
        vm_attach_lock: Arc::new(Mutex::new(())),
        project_lifecycle_lock: Arc::new(Mutex::new(())),
        host_command_conclusions,
        host_command_tasks: host_command_tasks.clone(),
        scratch_cleanup,
        bus,
        clipboard: Arc::clone(&clipboard),
        mcp_auth,
        vm_files: Arc::new(VmFileBroker::new()),
        file_shares: Arc::new(FileShareBroker::new()),
        dashboard,
        local_attachments,
        opening_tabs,
        voice,
        fonts_dir,
        tls_enabled: tls_config.is_some(),
        boot_id,
        shutdown: shutdown.clone(),
    });
    let vm_bridge_server =
        vm_bridge_listener.map(|bridge| bridge.spawn(Arc::clone(&context), shutdown.clone()));
    let router = build_router(Arc::clone(&context));
    log_server_listening(local_addr, tls_config.is_some(), &store, status);

    let serve_result = serve_router(listener, tls_config, router, shutdown.clone()).await;
    shutdown.cancel();

    shutdown_background_tasks(
        &context,
        daemon_event_relay,
        change_bridge,
        voice_reaper,
        vm_bridge_server,
        shutdown_watcher,
        host_command_tasks,
    )
    .await;
    serve_result
}

async fn shutdown_background_tasks(
    context: &ServerContext,
    daemon_event_relay: task::JoinHandle<()>,
    change_bridge: task::JoinHandle<()>,
    voice_reaper: task::JoinHandle<()>,
    vm_bridge_server: Option<task::JoinHandle<()>>,
    shutdown_watcher: task::JoinHandle<()>,
    host_command_tasks: TaskTracker,
) {
    context.clipboard.clear_pending();
    context.dashboard.shutdown().await;
    context.vm_files.shutdown().await;
    join_background_task(daemon_event_relay, "terminal daemon event").await;
    join_background_task(change_bridge, "change bridge").await;
    join_background_task(voice_reaper, "voice recognizer reaper").await;
    if let Some(vm_bridge_server) = vm_bridge_server {
        join_background_task(vm_bridge_server, "VM bridge server").await;
    }
    join_background_task(shutdown_watcher, "shutdown signal watcher").await;
    drain_task_tracker(host_command_tasks, "host command decision").await;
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
    store: &SqliteStore,
    tabs_changed: DeferSignal,
    voice: &VoiceRuntime,
    bus: Arc<ChangeHub>,
    shutdown: CancellationToken,
) -> task::JoinHandle<()> {
    let committed = store.change_log().consumer();
    let voice_model_changes = voice.subscribe_model_install_changes();
    tokio::spawn(async move {
        change_bridge::run(committed, tabs_changed, voice_model_changes, &bus, shutdown).await;
    })
}

async fn serve_router(
    listener: TcpListener,
    tls_config: Option<Arc<ServerConfig>>,
    router: Router,
    shutdown: CancellationToken,
) -> Result<(), ServerError> {
    match tls_config {
        Some(config) => {
            tls::serve(listener, config, router, shutdown).await;
            Ok(())
        }
        None => axum::serve(listener, router)
            .with_graceful_shutdown(shutdown.cancelled_owned())
            .await
            .map_err(|source| ServerError::Serve { source }),
    }
}

struct VmBridgeUrls {
    clipboard_base_url: String,
    mcp_url: String,
}

async fn init_vm_brokers(
    local_addr: SocketAddr,
    tls_enabled: bool,
    data_dir: &Path,
) -> Result<
    (
        Arc<ClipboardBroker>,
        Arc<McpTokenBroker>,
        Option<VmBridgeListener>,
    ),
    ServerError,
> {
    let (bridge_urls, vm_bridge_listener) =
        resolve_vm_bridge_urls(local_addr, tls_enabled, data_dir).await?;
    let clipboard = Arc::new(ClipboardBroker::new(
        bridge_urls.clipboard_base_url,
        data_dir.join("clipboard-runtime"),
    ));
    let mcp_signing_key = load_or_create_signing_key(data_dir).map_err(ServerError::McpAuth)?;
    let mcp_auth = Arc::new(
        McpTokenBroker::new(
            bridge_urls.mcp_url,
            data_dir.join("mcp-runtime"),
            mcp_signing_key,
        )
        .map_err(ServerError::McpAuth)?,
    );
    Ok((clipboard, mcp_auth, vm_bridge_listener))
}

async fn resolve_vm_bridge_urls(
    local_addr: SocketAddr,
    tls_enabled: bool,
    data_dir: &Path,
) -> Result<(VmBridgeUrls, Option<VmBridgeListener>), ServerError> {
    let clipboard_override = env_non_empty("BEAMSHIFT_CLIPBOARD_BASE_URL");
    let mcp_override = env_non_empty("BEAMSHIFT_MCP_URL");
    let needs_default_bridge = clipboard_override.is_none() || mcp_override.is_none();
    let vm_bridge_listener = if needs_default_bridge && tls_enabled {
        Some(VmBridgeListener::bind(data_dir).await?)
    } else {
        None
    };
    let port = vm_bridge_listener
        .as_ref()
        .map_or(local_addr.port(), VmBridgeListener::port);
    let urls = VmBridgeUrls {
        clipboard_base_url: clipboard_override
            .unwrap_or_else(|| format!("http://host.internal:{port}/api/clipboard")),
        mcp_url: mcp_override.unwrap_or_else(|| format!("http://host.internal:{port}/mcp")),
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
) -> Result<impl Future<Output = ()>, ServerError> {
    #[cfg(unix)]
    let mut sigterm = signal::unix::signal(signal::unix::SignalKind::terminate())
        .map_err(|source| ServerError::SignalHandler { source })?;

    let received = async move {
        #[cfg(unix)]
        {
            tokio::select! {
                ctrl_c = signal::ctrl_c() => {
                    if let Err(err) = ctrl_c {
                        error!(%err, "ctrl-c handler failed");
                    }
                }
                _ = sigterm.recv() => {}
            }
        }
        #[cfg(not(unix))]
        {
            if let Err(err) = signal::ctrl_c().await {
                error!(%err, "ctrl-c handler failed");
            }
        }
    };
    Ok(async move {
        tokio::select! {
            () = received => {
                info!("shutdown signal received");
                shutdown.cancel();
            }
            () = shutdown.cancelled() => {}
        }
    })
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
    tracing_subscriber::fmt().with_env_filter(filter).init();
}
