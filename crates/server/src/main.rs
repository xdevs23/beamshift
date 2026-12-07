// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod api;
mod assets;
mod auth;
mod board_api;
mod board_drafts_api;
mod board_relations_api;
mod board_snippets_api;
mod bus;
mod change_bridge;
mod clipboard;
mod error;
mod files_api;
mod fs_browse;
mod hostdo_api;
mod hostdo_hub;
mod hostdo_listener;
mod hostdo_wire;
mod routes;
mod term_ws;
mod vm_files;
mod vms;
mod voice_ws;
mod ws;

use std::env;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use beamshift_core::change::ChangeBus;
use beamshift_core::host_command::HostCommandStore;
use beamshift_core::store::Database;
use beamshift_pty::{ClipboardLifecycle, PtyRuntime, VmToolchain};
use beamshift_store::SqliteStore;
use beamshift_voice::VoiceRuntime;
use clap::Parser;
use tokio::net::TcpListener;
use tokio::signal;
use tokio_util::sync::CancellationToken;
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

use bus::ChangeHub;
use clipboard::ClipboardBroker;
use error::ServerError;
use hostdo_hub::HostdoHub;
use hostdo_listener::ApprovalSocket;
use routes::{ServerContext, build_router};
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
    let mut toolchain = resolve_toolchain(&args);
    let data_dir = args.data_dir.unwrap_or_else(default_data_dir);
    let fonts_dir = args.fonts_dir.or_else(default_fonts_dir);

    let listener = TcpListener::bind(args.bind)
        .await
        .map_err(|source| ServerError::Bind {
            address: args.bind,
            source,
        })?;
    let local_addr = listener.local_addr().map_err(|source| ServerError::Bind {
        address: args.bind,
        source,
    })?;

    let store = Arc::new(SqliteStore::open(&data_dir).map_err(ServerError::Store)?);
    let status = store.status().map_err(ServerError::Store)?;
    let (bus, tabs_changed) = ChangeHub::new();
    let bus = Arc::new(bus);
    let bus_trait: Arc<dyn ChangeBus> = bus.clone();
    let approval_socket = open_approval_socket(&store, &data_dir)?;
    toolchain.approval_socket = Some(approval_socket.path().to_path_buf());

    let clipboard_base_url = env_non_empty("BEAMSHIFT_CLIPBOARD_BASE_URL")
        .unwrap_or_else(|| format!("http://host.internal:{}/api/clipboard", local_addr.port()));
    let clipboard = Arc::new(ClipboardBroker::new(
        clipboard_base_url,
        data_dir.join("clipboard-runtime"),
    ));
    let clipboard_lifecycle: Arc<dyn ClipboardLifecycle> = clipboard.clone();
    let pty = Arc::new(PtyRuntime::new(
        toolchain,
        bus_trait,
        Some(clipboard_lifecycle),
    ));
    let shutdown = CancellationToken::new();
    let change_bridge = tokio::spawn({
        let committed = store.change_log().consumer();
        let bus = Arc::clone(&bus);
        let shutdown = shutdown.clone();
        async move { change_bridge::run(committed, tabs_changed, &bus, shutdown).await }
    });
    let hostdo = Arc::new(HostdoHub::new(Arc::clone(&store)));
    let hostdo_server = tokio::spawn(Arc::clone(&hostdo).serve(approval_socket, shutdown.clone()));
    let voice = Arc::new(VoiceRuntime::new(&data_dir));
    let voice_reaper = voice.spawn_idle_reaper(shutdown.clone());

    let context = Arc::new(ServerContext {
        store: Arc::clone(&store),
        pty: Arc::clone(&pty),
        bus,
        clipboard: Arc::clone(&clipboard),
        vm_files: Arc::new(VmFileBroker::new()),
        hostdo,
        voice,
        fonts_dir,
        shutdown: shutdown.clone(),
    });
    let router = build_router(context);

    info!(
        %local_addr,
        store = %store.path().display(),
        schema_version = status.schema_version.as_u32(),
        wal = status.wal_enabled,
        "beamshift-server listening"
    );

    let shutdown_signal = wait_for_shutdown_signal(shutdown)?;
    let serve_result = axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal)
        .await
        .map_err(|source| ServerError::Serve { source });

    pty.shutdown_all();
    clipboard.cleanup_all();
    if let Err(err) = change_bridge.await {
        error!(%err, "change bridge task ended abnormally");
    }
    if let Err(err) = hostdo_server.await {
        error!(%err, "host command socket task ended abnormally");
    }
    if let Err(err) = voice_reaper.await {
        error!(%err, "voice recognizer reaper task ended abnormally");
    }
    serve_result
}

/// Expires requests whose connections ended with the previous run, then binds the approval socket.
fn open_approval_socket(
    store: &SqliteStore,
    data_dir: &Path,
) -> Result<ApprovalSocket, ServerError> {
    let expired = store
        .expire_pending_host_commands()
        .map_err(ServerError::Store)?;
    if expired > 0 {
        info!(
            expired,
            "expired host command requests left pending by the previous run"
        );
    }
    ApprovalSocket::bind(data_dir).map_err(ServerError::ApprovalSocket)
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

fn wait_for_shutdown_signal(
    shutdown: CancellationToken,
) -> Result<impl std::future::Future<Output = ()>, ServerError> {
    #[cfg(unix)]
    let mut sigterm = signal::unix::signal(signal::unix::SignalKind::terminate())
        .map_err(|source| ServerError::SignalHandler { source })?;

    Ok(async move {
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
        info!("shutdown signal received");
        shutdown.cancel();
    })
}

fn default_data_dir() -> PathBuf {
    env::var_os("XDG_DATA_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".local/share"))
        })
        .unwrap_or_else(|| PathBuf::from(".local/share"))
        .join("beamshift")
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
