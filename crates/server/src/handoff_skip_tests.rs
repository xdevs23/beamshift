// SPDX-License-Identifier: AGPL-3.0-only

use std::env;
use std::error::Error;
use std::ffi::OsString;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::process;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use beamshift_contracts::{ComponentKind, ComponentVersions};
use beamshift_server::build_info::{
    HandoffIdentityDecision, SERVER_VERSION, ServerBuildIdentity, WEB_ASSETS_HASH,
    component_versions, current_executable_sha256, current_runtime_env_sha256,
};
use beamshift_server::control::{
    ControlErrorWire, ControlListenerHandoff, ControlRuntime, ControlRuntimeConfig, ControlServer,
    HandoffFuture, HandoffHandler, HandoffRequest, ServerLock, ServerRunDirectory,
};
use beamshift_store::SqliteStore;
use clap::Parser;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{Args, request_running_server_handoff};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        let short = &Uuid::new_v4().simple().to_string()[..8];
        let path = env::temp_dir().join(format!("bs-ho-{label}-{short}"));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("cleanup failed for {}: {err}", self.path.display());
        }
    }
}

struct RecordingHandoffHandler {
    calls: Arc<AtomicUsize>,
    next_pid: u32,
}

impl HandoffHandler for RecordingHandoffHandler {
    fn handle_handoff(&self, _request: HandoffRequest) -> HandoffFuture<'_> {
        let calls = Arc::clone(&self.calls);
        let next_pid = self.next_pid;
        Box::pin(async move {
            let attempt = calls.fetch_add(1, Ordering::SeqCst) + 1;
            Err(ControlErrorWire::HandoffFailed {
                message: format!("recorded handoff attempt {attempt} toward pid {next_pid}"),
            })
        })
    }
}

struct FixtureConfig {
    version: String,
    web_assets_hash: String,
    components: ComponentVersions,
    executable_sha256: Option<String>,
    runtime_env_sha256: Option<String>,
    bind_addr: SocketAddr,
    bound_addr: SocketAddr,
    tls_enabled: bool,
}

impl FixtureConfig {
    fn matching_current(executable_sha256: Option<String>) -> Self {
        Self {
            version: SERVER_VERSION.to_owned(),
            web_assets_hash: WEB_ASSETS_HASH.to_owned(),
            components: component_versions(),
            executable_sha256,
            runtime_env_sha256: Some(current_runtime_env_sha256()),
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            bound_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 18_787),
            tls_enabled: false,
        }
    }
}

struct RunningControlFixture {
    _temp: TempDir,
    _lock: ServerLock,
    _handoff_tx: ControlListenerHandoff,
    socket_path: PathBuf,
    shutdown: CancellationToken,
    server_task: tokio::task::JoinHandle<()>,
    handoff_calls: Arc<AtomicUsize>,
}

impl RunningControlFixture {
    fn start(label: &str, config: FixtureConfig) -> Result<Self, Box<dyn Error>> {
        let temp = TempDir::new(label)?;
        let run_dir = ServerRunDirectory::new(&temp.path);
        let lock = ServerLock::acquire(&run_dir)?;
        let socket = lock.bind_control_socket()?;
        let socket_path = socket.path().to_path_buf();
        let store = Arc::new(SqliteStore::open(&temp.path)?);
        let shutdown = CancellationToken::new();
        let handoff_calls = Arc::new(AtomicUsize::new(0));
        let handler: Arc<dyn HandoffHandler> = Arc::new(RecordingHandoffHandler {
            calls: Arc::clone(&handoff_calls),
            next_pid: 99_999,
        });
        let runtime = Arc::new(ControlRuntime::new(ControlRuntimeConfig {
            pid: process::id(),
            version: config.version,
            web_assets_hash: config.web_assets_hash,
            components: config.components,
            executable_sha256: config.executable_sha256,
            runtime_env_sha256: config.runtime_env_sha256,
            running_daemon_hash: None,
            component_rollouts: None,
            boot_id: String::from("boot-handoff-skip-test"),
            started_at_ms: 1_700_000_000_000,
            bind_addr: config.bind_addr,
            bound_addr: config.bound_addr,
            vm_bridge_addr: None,
            tls_enabled: config.tls_enabled,
            tailscale_socket: temp.path.join("missing-tailscaled.sock"),
            data_dir: temp.path.clone(),
            control_socket_path: run_dir.control_socket_path(),
            log_path: run_dir.log_path(),
            store,
            shutdown: shutdown.clone(),
            on_stop: None,
            handoff_handler: Some(handler),
        }));
        let (handoff_tx, handoff_rx) = ControlListenerHandoff::pair();
        let server_task = ControlServer::spawn_with_handoff(socket, runtime, handoff_rx);
        Ok(Self {
            _temp: temp,
            _lock: lock,
            _handoff_tx: handoff_tx,
            socket_path,
            shutdown,
            server_task,
            handoff_calls,
        })
    }

    async fn stop(self) -> Result<(), Box<dyn Error>> {
        self.shutdown.cancel();
        self.server_task.await?;
        Ok(())
    }
}

fn parse_args(argv: &[&str]) -> Result<(Args, Vec<OsString>), Box<dyn Error>> {
    let mut full = Vec::with_capacity(argv.len() + 1);
    full.push("beamshift-server");
    full.extend_from_slice(argv);
    let parsed = Args::try_parse_from(full)?;
    let raw = argv.iter().map(OsString::from).collect();
    Ok((parsed, raw))
}

#[tokio::test]
async fn request_handoff_skips_when_running_server_matches_current_binary()
-> Result<(), Box<dyn Error>> {
    let exe_sha = current_executable_sha256()?;
    let fixture =
        RunningControlFixture::start("same", FixtureConfig::matching_current(Some(exe_sha)))?;

    let (default_args, default_raw) = parse_args(&[])?;
    let summary =
        request_running_server_handoff(&fixture.socket_path, &default_args, &default_raw).await?;
    assert_eq!(fixture.handoff_calls.load(Ordering::SeqCst), 0);
    assert!(summary.contains("beamshift-server is already running the same version"));
    assert!(summary.contains(SERVER_VERSION));
    assert!(summary.contains(&format!("pid {}", process::id())));
    assert!(!summary.contains('\u{2014}'));
    assert!(!summary.contains(';'));

    let (same_bind_args, same_bind_raw) = parse_args(&["--bind", "127.0.0.1:0"])?;
    drop(
        request_running_server_handoff(&fixture.socket_path, &same_bind_args, &same_bind_raw)
            .await?,
    );
    assert_eq!(fixture.handoff_calls.load(Ordering::SeqCst), 0);

    let (same_bound_args, same_bound_raw) = parse_args(&["--bind", "127.0.0.1:18787"])?;
    drop(
        request_running_server_handoff(&fixture.socket_path, &same_bound_args, &same_bound_raw)
            .await?,
    );
    assert_eq!(fixture.handoff_calls.load(Ordering::SeqCst), 0);

    fixture.stop().await
}

#[tokio::test]
async fn request_handoff_proceeds_when_version_web_assets_or_component_differs()
-> Result<(), Box<dyn Error>> {
    let exe_sha = current_executable_sha256()?;
    let (args, raw_args) = parse_args(&[])?;

    let mut version_cfg = FixtureConfig::matching_current(Some(exe_sha.clone()));
    version_cfg.version = String::from("9.9.9-different");
    let version_fixture = RunningControlFixture::start("ver", version_cfg)?;
    let version_result =
        request_running_server_handoff(&version_fixture.socket_path, &args, &raw_args).await;
    assert!(version_result.is_err());
    assert_eq!(version_fixture.handoff_calls.load(Ordering::SeqCst), 1);
    version_fixture.stop().await?;

    let mut web_cfg = FixtureConfig::matching_current(Some(exe_sha.clone()));
    web_cfg.web_assets_hash = String::from("0000111122223333");
    web_cfg
        .components
        .set_known(ComponentKind::WebAssets, "0000111122223333");
    let web_fixture = RunningControlFixture::start("web", web_cfg)?;
    let web_result =
        request_running_server_handoff(&web_fixture.socket_path, &args, &raw_args).await;
    assert!(web_result.is_err());
    assert_eq!(web_fixture.handoff_calls.load(Ordering::SeqCst), 1);
    web_fixture.stop().await?;

    let mut daemon_cfg = FixtureConfig::matching_current(Some(exe_sha));
    daemon_cfg
        .components
        .set_known(ComponentKind::Daemon, "different-daemon-hash");
    let daemon_fixture = RunningControlFixture::start("dmn", daemon_cfg)?;
    let daemon_result =
        request_running_server_handoff(&daemon_fixture.socket_path, &args, &raw_args).await;
    assert!(daemon_result.is_err());
    assert_eq!(daemon_fixture.handoff_calls.load(Ordering::SeqCst), 1);
    daemon_fixture.stop().await
}

#[tokio::test]
async fn request_handoff_proceeds_when_runtime_env_differs_or_is_missing()
-> Result<(), Box<dyn Error>> {
    let exe_sha = current_executable_sha256()?;
    let (args, raw_args) = parse_args(&[])?;

    let mut changed_env_cfg = FixtureConfig::matching_current(Some(exe_sha.clone()));
    changed_env_cfg.runtime_env_sha256 = Some(String::from(
        "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
    ));
    let changed_env_fixture = RunningControlFixture::start("env-diff", changed_env_cfg)?;
    let changed_env_result =
        request_running_server_handoff(&changed_env_fixture.socket_path, &args, &raw_args).await;
    assert!(changed_env_result.is_err());
    assert_eq!(changed_env_fixture.handoff_calls.load(Ordering::SeqCst), 1);
    changed_env_fixture.stop().await?;

    let mut missing_env_cfg = FixtureConfig::matching_current(Some(exe_sha));
    missing_env_cfg.runtime_env_sha256 = None;
    let missing_env_fixture = RunningControlFixture::start("env-none", missing_env_cfg)?;
    let missing_env_result =
        request_running_server_handoff(&missing_env_fixture.socket_path, &args, &raw_args).await;
    assert!(missing_env_result.is_err());
    assert_eq!(missing_env_fixture.handoff_calls.load(Ordering::SeqCst), 1);
    missing_env_fixture.stop().await
}

#[tokio::test]
async fn request_handoff_proceeds_when_bind_or_tls_flags_differ() -> Result<(), Box<dyn Error>> {
    let exe_sha = current_executable_sha256()?;

    let http_fixture = RunningControlFixture::start(
        "flags-http",
        FixtureConfig::matching_current(Some(exe_sha.clone())),
    )?;

    let (diff_port_args, diff_port_raw) = parse_args(&["--bind", "127.0.0.1:19999"])?;
    let diff_port_result =
        request_running_server_handoff(&http_fixture.socket_path, &diff_port_args, &diff_port_raw)
            .await;
    assert!(diff_port_result.is_err());
    assert_eq!(http_fixture.handoff_calls.load(Ordering::SeqCst), 1);

    let (diff_ip_args, diff_ip_raw) = parse_args(&["--bind", "0.0.0.0:18787"])?;
    let diff_ip_result =
        request_running_server_handoff(&http_fixture.socket_path, &diff_ip_args, &diff_ip_raw)
            .await;
    assert!(diff_ip_result.is_err());
    assert_eq!(http_fixture.handoff_calls.load(Ordering::SeqCst), 2);

    let (enable_tls_args, enable_tls_raw) = parse_args(&["--tls"])?;
    let enable_tls_result = request_running_server_handoff(
        &http_fixture.socket_path,
        &enable_tls_args,
        &enable_tls_raw,
    )
    .await;
    assert!(enable_tls_result.is_err());
    assert_eq!(http_fixture.handoff_calls.load(Ordering::SeqCst), 3);
    http_fixture.stop().await?;

    let mut tls_cfg = FixtureConfig::matching_current(Some(exe_sha));
    tls_cfg.tls_enabled = true;
    let tls_fixture = RunningControlFixture::start("flags-tls", tls_cfg)?;

    let (same_tls_args, same_tls_raw) = parse_args(&["--tls"])?;
    let same_tls_summary =
        request_running_server_handoff(&tls_fixture.socket_path, &same_tls_args, &same_tls_raw)
            .await?;
    assert!(same_tls_summary.contains("already running the same version"));
    assert_eq!(tls_fixture.handoff_calls.load(Ordering::SeqCst), 0);

    let (disable_tls_args, disable_tls_raw) = parse_args(&[])?;
    let disable_tls_result = request_running_server_handoff(
        &tls_fixture.socket_path,
        &disable_tls_args,
        &disable_tls_raw,
    )
    .await;
    assert!(disable_tls_result.is_err());
    assert_eq!(tls_fixture.handoff_calls.load(Ordering::SeqCst), 1);
    tls_fixture.stop().await
}

#[tokio::test]
async fn request_handoff_proceeds_when_executable_sha256_differs_or_missing_on_dev_build()
-> Result<(), Box<dyn Error>> {
    let (args, raw_args) = parse_args(&[])?;

    let rebuilt_fixture = RunningControlFixture::start(
        "rebuilt",
        FixtureConfig::matching_current(Some(String::from(
            "0000000000000000000000000000000000000000000000000000000000000000",
        ))),
    )?;
    let rebuilt_result =
        request_running_server_handoff(&rebuilt_fixture.socket_path, &args, &raw_args).await;
    assert!(rebuilt_result.is_err());
    assert_eq!(rebuilt_fixture.handoff_calls.load(Ordering::SeqCst), 1);
    rebuilt_fixture.stop().await?;

    if !ServerBuildIdentity::current_metadata().has_pinned_build_hashes() {
        let missing_sha_fixture =
            RunningControlFixture::start("nosha", FixtureConfig::matching_current(None))?;
        let missing_sha_result =
            request_running_server_handoff(&missing_sha_fixture.socket_path, &args, &raw_args)
                .await;
        assert!(missing_sha_result.is_err());
        assert_eq!(missing_sha_fixture.handoff_calls.load(Ordering::SeqCst), 1);
        missing_sha_fixture.stop().await?;
    }
    Ok(())
}

#[test]
fn handoff_identity_decision_handles_pinned_and_unpinned_builds() {
    let pinned_running = ServerBuildIdentity {
        version: String::from("0.1.0"),
        web_assets_hash: String::from("abcd1234"),
        components: ComponentVersions::new()
            .with_known(ComponentKind::WebAssets, "abcd1234")
            .with_known(ComponentKind::Server, "srv-pinned-1")
            .with_known(ComponentKind::Daemon, "dmn-pinned-1")
            .with_known(ComponentKind::Agentd, "agd-pinned-1"),
        executable_sha256: None,
        runtime_env_sha256: Some(String::from("env-1")),
    };
    let pinned_incoming = ServerBuildIdentity {
        executable_sha256: Some(String::from("sha-1")),
        ..pinned_running.clone()
    };
    assert_eq!(
        pinned_incoming.compare_with_running(&pinned_running),
        HandoffIdentityDecision::SkipSameBuild
    );

    let unpinned_running = ServerBuildIdentity {
        version: String::from("0.1.0"),
        web_assets_hash: String::from("abcd1234"),
        components: ComponentVersions::new()
            .with_known(ComponentKind::WebAssets, "abcd1234")
            .with_known(ComponentKind::Server, "dev-server-0.1.0-debug"),
        executable_sha256: None,
        runtime_env_sha256: Some(String::from("env-1")),
    };
    let unpinned_incoming = ServerBuildIdentity {
        executable_sha256: Some(String::from("sha-1")),
        ..unpinned_running.clone()
    };
    assert_eq!(
        unpinned_incoming.compare_with_running(&unpinned_running),
        HandoffIdentityDecision::HandoffRequired
    );
}
