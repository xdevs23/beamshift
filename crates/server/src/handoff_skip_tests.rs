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
    component_versions, current_executable_sha256,
};
use beamshift_server::control::{
    ControlErrorWire, ControlListenerHandoff, ControlRuntime, ControlRuntimeConfig, ControlServer,
    HandoffFuture, HandoffHandler, HandoffRequest, ServerLock, ServerRunDirectory,
};
use beamshift_store::SqliteStore;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::request_running_server_handoff;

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
    fn start(
        label: &str,
        version: &str,
        web_assets_hash: &str,
        components: ComponentVersions,
        executable_sha256: Option<String>,
    ) -> Result<Self, Box<dyn Error>> {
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
            version: version.to_owned(),
            web_assets_hash: web_assets_hash.to_owned(),
            components,
            executable_sha256,
            running_daemon_hash: None,
            component_rollouts: None,
            boot_id: String::from("boot-handoff-skip-test"),
            started_at_ms: 1_700_000_000_000,
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            bound_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 18_787),
            vm_bridge_addr: None,
            tls_enabled: false,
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

#[tokio::test]
async fn request_handoff_skips_when_running_server_matches_current_binary()
-> Result<(), Box<dyn Error>> {
    let exe_sha = current_executable_sha256()?;
    let fixture = RunningControlFixture::start(
        "same",
        SERVER_VERSION,
        WEB_ASSETS_HASH,
        component_versions(),
        Some(exe_sha),
    )?;

    let summary = request_running_server_handoff(&fixture.socket_path, &[] as &[OsString]).await?;
    assert_eq!(fixture.handoff_calls.load(Ordering::SeqCst), 0);
    assert!(summary.contains("beamshift-server is already running the same version"));
    assert!(summary.contains(SERVER_VERSION));
    assert!(summary.contains(&format!("pid {}", process::id())));
    assert!(!summary.contains('\u{2014}'));
    assert!(!summary.contains(';'));

    fixture.stop().await
}

#[tokio::test]
async fn request_handoff_proceeds_when_version_web_assets_or_component_differs()
-> Result<(), Box<dyn Error>> {
    let exe_sha = current_executable_sha256()?;

    let version_fixture = RunningControlFixture::start(
        "ver",
        "9.9.9-different",
        WEB_ASSETS_HASH,
        component_versions(),
        Some(exe_sha.clone()),
    )?;
    let version_result =
        request_running_server_handoff(&version_fixture.socket_path, &[] as &[OsString]).await;
    assert!(version_result.is_err());
    assert_eq!(version_fixture.handoff_calls.load(Ordering::SeqCst), 1);
    version_fixture.stop().await?;

    let mut diff_web_components = component_versions();
    diff_web_components.set_known(ComponentKind::WebAssets, "0000111122223333");
    let web_fixture = RunningControlFixture::start(
        "web",
        SERVER_VERSION,
        "0000111122223333",
        diff_web_components,
        Some(exe_sha.clone()),
    )?;
    let web_result =
        request_running_server_handoff(&web_fixture.socket_path, &[] as &[OsString]).await;
    assert!(web_result.is_err());
    assert_eq!(web_fixture.handoff_calls.load(Ordering::SeqCst), 1);
    web_fixture.stop().await?;

    let mut diff_daemon_components = component_versions();
    diff_daemon_components.set_known(ComponentKind::Daemon, "different-daemon-hash");
    let daemon_fixture = RunningControlFixture::start(
        "dmn",
        SERVER_VERSION,
        WEB_ASSETS_HASH,
        diff_daemon_components,
        Some(exe_sha),
    )?;
    let daemon_result =
        request_running_server_handoff(&daemon_fixture.socket_path, &[] as &[OsString]).await;
    assert!(daemon_result.is_err());
    assert_eq!(daemon_fixture.handoff_calls.load(Ordering::SeqCst), 1);
    daemon_fixture.stop().await
}

#[tokio::test]
async fn request_handoff_proceeds_when_executable_sha256_differs_or_missing_on_dev_build()
-> Result<(), Box<dyn Error>> {
    let rebuilt_fixture = RunningControlFixture::start(
        "rebuilt",
        SERVER_VERSION,
        WEB_ASSETS_HASH,
        component_versions(),
        Some(String::from(
            "0000000000000000000000000000000000000000000000000000000000000000",
        )),
    )?;
    let rebuilt_result =
        request_running_server_handoff(&rebuilt_fixture.socket_path, &[] as &[OsString]).await;
    assert!(rebuilt_result.is_err());
    assert_eq!(rebuilt_fixture.handoff_calls.load(Ordering::SeqCst), 1);
    rebuilt_fixture.stop().await?;

    if !ServerBuildIdentity::current_metadata().has_pinned_build_hashes() {
        let missing_sha_fixture = RunningControlFixture::start(
            "nosha",
            SERVER_VERSION,
            WEB_ASSETS_HASH,
            component_versions(),
            None,
        )?;
        let missing_sha_result =
            request_running_server_handoff(&missing_sha_fixture.socket_path, &[] as &[OsString])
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
