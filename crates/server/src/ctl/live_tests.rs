// SPDX-License-Identifier: AGPL-3.0-only

use std::env;
use std::error::Error;
use std::fs;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::process;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use beamshift_contracts::{ComponentKind, ComponentVersions};
use beamshift_core::access::AccessStore;
use beamshift_store::SqliteStore;
use clap::Parser;
use tokio::net::UnixListener;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::control::{
    AuthorizeResponse, ControlListenerHandoff, ControlRuntime, ControlRuntimeConfig, ControlServer,
    ServerLock, ServerRunDirectory, ServerStatus,
};

use super::{Cli, StopOutput, execute};

struct TempDataDir {
    path: PathBuf,
}

impl TempDataDir {
    fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        let path = env::temp_dir().join(format!("beamshift-ctl-{label}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDataDir {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.path)
            && err.kind() != io::ErrorKind::NotFound
        {
            eprintln!("cleanup failed for {}: {err}", self.path.display());
        }
    }
}

struct LiveControlFixture {
    temp: TempDataDir,
    run_dir: ServerRunDirectory,
    store: Arc<SqliteStore>,
    shutdown: CancellationToken,
    on_stop_called: Arc<AtomicBool>,
    server_task: tokio::task::JoinHandle<()>,
    control_handoff: ControlListenerHandoff,
    _lock: ServerLock,
}

impl LiveControlFixture {
    fn start(label: &str, tls_enabled: bool) -> Result<Self, Box<dyn Error>> {
        let temp = TempDataDir::new(label)?;
        let run_dir = ServerRunDirectory::new(&temp.path);
        let lock = ServerLock::acquire(&run_dir)?;
        let socket = lock.bind_control_socket()?;
        let store = Arc::new(SqliteStore::open(&temp.path)?);
        let shutdown = CancellationToken::new();
        let on_stop_called = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&on_stop_called);
        let runtime = Arc::new(ControlRuntime::new(ControlRuntimeConfig {
            pid: process::id(),
            version: String::from("0.1.0-ctl-test"),
            web_assets_hash: String::from("abcdef0123456789"),
            components: ComponentVersions::new()
                .with_known(ComponentKind::WebAssets, "abcdef0123456789")
                .with_known(ComponentKind::Server, "srv-ctl-hash")
                .with_known(ComponentKind::Daemon, "dmn-ctl-hash")
                .with_known(ComponentKind::Agentd, "agd-ctl-hash"),
            executable_sha256: None,
            runtime_env_sha256: None,
            running_daemon_hash: Some(Arc::new(|| Some(String::from("dmn-ctl-hash")))),
            component_rollouts: None,
            boot_id: String::from("boot-ctl-1"),
            started_at_ms: 1_700_000_000_000,
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            bound_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 18_787),
            vm_bridge_addr: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 19_001)),
            tls_enabled,
            tailscale_socket: temp.path.join("missing-tailscaled.sock"),
            data_dir: temp.path.clone(),
            control_socket_path: run_dir.control_socket_path(),
            log_path: run_dir.log_path(),
            store: Arc::clone(&store),
            shutdown: shutdown.clone(),
            on_stop: Some(Arc::new(move || {
                stop_flag.store(true, Ordering::SeqCst);
            })),
            handoff_handler: None,
        }));
        let (control_handoff, control_handoff_rx) = ControlListenerHandoff::pair();
        let server_task = ControlServer::spawn_with_handoff(socket, runtime, control_handoff_rx);
        Ok(Self {
            temp,
            run_dir,
            store,
            shutdown,
            on_stop_called,
            server_task,
            control_handoff,
            _lock: lock,
        })
    }

    async fn finish(self) -> Result<(), Box<dyn Error>> {
        self.shutdown.cancel();
        self.server_task.await?;
        drop(self.control_handoff);
        Ok(())
    }
}

#[tokio::test]
async fn end_to_end_status_and_stop_over_control_socket() -> Result<(), Box<dyn Error>> {
    let fixture = LiveControlFixture::start("e2e-status", false)?;
    let data_dir_arg = fixture.temp.path.to_string_lossy().into_owned();

    let status_out = execute(
        Cli::try_parse_from(["beamshift-ctl", "--data-dir", &data_dir_arg, "status"])?,
        None,
    )
    .await?;
    assert!(status_out.stderr.is_empty());
    assert!(
        status_out
            .stdout
            .contains(&format!("pid {}", process::id()))
    );
    assert!(status_out.stdout.contains("Version: 0.1.0-ctl-test"));
    assert!(status_out.stdout.contains("Web assets: abcdef0123456789"));
    assert!(status_out.stdout.contains("Components:"));
    assert!(status_out.stdout.contains("    server: srv-ctl-hash"));
    assert!(status_out.stdout.contains("    daemon: dmn-ctl-hash\n"));
    assert!(status_out.stdout.contains("    agentd: agd-ctl-hash"));
    assert!(
        status_out
            .stdout
            .contains("Bound: 127.0.0.1:18787 (configured: 127.0.0.1:0)")
    );
    assert!(status_out.stdout.contains("VM bridge: 127.0.0.1:19001"));
    assert!(status_out.stdout.contains("TLS: disabled"));
    assert!(status_out.stdout.contains("URL: http://127.0.0.1:18787"));

    let status_json = execute(
        Cli::try_parse_from([
            "beamshift-ctl",
            "status",
            "--data-dir",
            &data_dir_arg,
            "--json",
        ])?,
        None,
    )
    .await?;
    let parsed_status: ServerStatus = serde_json::from_str(&status_json.stdout)?;
    assert_eq!(parsed_status.pid, process::id());
    assert_eq!(parsed_status.web_assets_hash, "abcdef0123456789");
    assert_eq!(
        parsed_status.components.get_known(ComponentKind::Server),
        Some("srv-ctl-hash")
    );
    assert_eq!(
        parsed_status.components.get_known(ComponentKind::Daemon),
        Some("dmn-ctl-hash")
    );
    assert_eq!(
        parsed_status.running_daemon_hash.as_deref(),
        Some("dmn-ctl-hash")
    );

    let stop_out = execute(
        Cli::try_parse_from(["beamshift-ctl", "--data-dir", &data_dir_arg, "stop"])?,
        None,
    )
    .await?;
    assert_eq!(stop_out.stdout, "beamshift-server is stopping.\n");
    assert!(fixture.on_stop_called.load(Ordering::SeqCst));
    assert!(fixture.shutdown.is_cancelled());
    fixture.server_task.await?;

    let after_stop = execute(
        Cli::try_parse_from(["beamshift-ctl", "--data-dir", &data_dir_arg, "status"])?,
        None,
    )
    .await;
    match after_stop {
        Err(err) => {
            let text = err.to_string();
            assert!(text.contains("beamshift-server is not running"));
            assert!(text.contains(&format!("beamshift-server --data-dir {data_dir_arg}")));
        }
        Ok(other) => return Err(format!("expected not-running error, got {other:?}").into()),
    }

    let json_fixture = LiveControlFixture::start("e2e-stop-json", false)?;
    let json_dir = json_fixture.temp.path.to_string_lossy().into_owned();
    let stop_json = execute(
        Cli::try_parse_from(["beamshift-ctl", "--data-dir", &json_dir, "stop", "--json"])?,
        None,
    )
    .await?;
    let parsed_stop: StopOutput = serde_json::from_str(&stop_json.stdout)?;
    assert_eq!(parsed_stop.status, "stopping");
    json_fixture.server_task.await?;
    Ok(())
}

#[tokio::test]
async fn end_to_end_authorize_over_control_socket() -> Result<(), Box<dyn Error>> {
    let fixture = LiveControlFixture::start("e2e-auth", false)?;
    let data_dir_arg = fixture.temp.path.to_string_lossy().into_owned();

    let auth_out = execute(
        Cli::try_parse_from([
            "beamshift-ctl",
            "--data-dir",
            &data_dir_arg,
            "authorize",
            "--label",
            "Workstation",
            "--ttl-mins",
            "20",
        ])?,
        None,
    )
    .await?;
    assert!(auth_out.stderr.is_empty());
    assert!(auth_out.stdout.contains(
        "Open this one-time link in your browser (role: owner, label: Workstation, expires in 20 minutes):"
    ));
    assert!(
        auth_out
            .stdout
            .contains("http://127.0.0.1:18787/auth/redeem?token=")
    );

    let unknown_role_err = execute(
        Cli::try_parse_from([
            "beamshift-ctl",
            "--data-dir",
            &data_dir_arg,
            "authorize",
            "--role",
            "does-not-exist",
        ])?,
        None,
    )
    .await;
    match unknown_role_err {
        Err(err) => assert!(
            err.to_string()
                .contains("role 'does-not-exist' was not found")
        ),
        Ok(other) => return Err(format!("expected unknown role error, got {other:?}").into()),
    }

    fixture.finish().await?;
    Ok(())
}

#[tokio::test]
async fn end_to_end_authorize_url_overrides_and_socket_flag() -> Result<(), Box<dyn Error>> {
    let fixture = LiveControlFixture::start("e2e-auth-url", false)?;
    let reviewer = fixture.store.create_role("reviewer")?;
    let data_dir_arg = fixture.temp.path.to_string_lossy().into_owned();
    let socket_path = fixture.run_dir.control_socket_path();
    let socket_arg = socket_path.to_string_lossy();

    let auth_env_override = execute(
        Cli::try_parse_from([
            "beamshift-ctl",
            "--data-dir",
            &data_dir_arg,
            "authorize",
            "--role",
            &reviewer.id.as_i64().to_string(),
            "--permanent",
            "--json",
        ])?,
        Some("https://env.beam.example/"),
    )
    .await?;
    let parsed_auth: AuthorizeResponse = serde_json::from_str(&auth_env_override.stdout)?;
    assert_eq!(parsed_auth.role_id, reviewer.id.as_i64());
    assert_eq!(parsed_auth.role_name, "reviewer");
    assert!(!parsed_auth.single_use);
    assert_eq!(parsed_auth.ttl_mins, None);
    assert_eq!(
        parsed_auth.base_urls,
        vec![String::from("https://env.beam.example")]
    );
    assert_eq!(
        parsed_auth.redeem_urls,
        vec![format!(
            "https://env.beam.example/auth/redeem?token={}",
            parsed_auth.token
        )]
    );

    let auth_flag_wins = execute(
        Cli::try_parse_from([
            "beamshift-ctl",
            "--socket",
            socket_arg.as_ref(),
            "authorize",
            "--url",
            "https://flag.beam.example/",
            "--json",
        ])?,
        Some("https://env.beam.example/"),
    )
    .await?;
    let parsed_flag_auth: AuthorizeResponse = serde_json::from_str(&auth_flag_wins.stdout)?;
    assert_eq!(
        parsed_flag_auth.base_urls,
        vec![String::from("https://flag.beam.example")]
    );

    let stored_links = fixture.store.list_access_links()?;
    assert!(
        stored_links
            .iter()
            .any(|link| link.id.as_i64() == parsed_auth.link_id)
    );
    assert!(
        stored_links
            .iter()
            .any(|link| link.id.as_i64() == parsed_flag_auth.link_id)
    );

    fixture.finish().await?;
    Ok(())
}

#[tokio::test]
async fn end_to_end_tls_authorize_surfaces_discovery_notices_and_stale_socket_error()
-> Result<(), Box<dyn Error>> {
    let fixture = LiveControlFixture::start("e2e-tls", true)?;
    let data_dir_arg = fixture.temp.path.to_string_lossy().into_owned();

    let auth_out = execute(
        Cli::try_parse_from(["beamshift-ctl", "--data-dir", &data_dir_arg, "authorize"])?,
        None,
    )
    .await?;
    assert!(
        auth_out
            .stderr
            .contains("beamshift-ctl: note: Tailscale HTTPS domain discovery failed:")
    );
    assert!(
        auth_out
            .stdout
            .contains("https://127.0.0.1:18787/auth/redeem?token=")
    );

    fixture.finish().await?;

    let stale_temp = TempDataDir::new("stale-sock")?;
    let stale_run_dir = ServerRunDirectory::new(&stale_temp.path);
    stale_run_dir.create()?;
    let stale_socket_path = stale_run_dir.control_socket_path();
    let listener = UnixListener::bind(&stale_socket_path)?;
    drop(listener);
    assert!(stale_socket_path.exists());

    let stale_data_dir_arg = stale_temp.path.to_string_lossy().into_owned();
    let stale_err = execute(
        Cli::try_parse_from(["beamshift-ctl", "--data-dir", &stale_data_dir_arg, "status"])?,
        None,
    )
    .await;
    match stale_err {
        Err(err) => {
            let text = err.to_string();
            assert!(text.contains("beamshift-server is not running"));
            assert!(text.contains("stale control socket"));
            assert!(text.contains(&format!("beamshift-server --data-dir {stale_data_dir_arg}")));
        }
        Ok(other) => return Err(format!("expected stale socket error, got {other:?}").into()),
    }
    Ok(())
}
