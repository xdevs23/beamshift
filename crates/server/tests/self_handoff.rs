// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod support;

use std::env;
use std::error::Error;
use std::fs::{self, Permissions};
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener as StdTcpListener};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use beamshift_contracts::HealthStatus;
use beamshift_core::project::ProjectId;
use beamshift_core::terminal::{LaunchSpec, TabId, TabOwner, TerminalSize};
use beamshift_daemon_protocol::client::DaemonClient;
use beamshift_daemon_protocol::frame::{FrameReader, FrameWriter};
use beamshift_daemon_protocol::protocol::{
    ClientHello, DaemonCapabilities, DaemonCapability, DaemonReady, LEGACY_WIRE_COMPAT_VERSION,
    RpcRequest, RpcResponse, ServerEvent, TabKindWire, TabMetaWire, TabOwnerWire, TabStateWire,
    VmToolchainWire,
};
use beamshift_daemon_protocol::run_dir::RunDirectory;
use beamshift_server::component_rollout::{
    ComponentRolloutBackend, ComponentRolloutCoordinator, DaemonRolloutBackend, VmLaunchDaemonBlock,
};
use beamshift_server::control::{
    AuthorizeRequest, ComponentRolloutState, ControlClient, ControlClientError, ControlErrorWire,
    HandoffRequest, TlsMode,
};
use rustix::process::{Pid, Signal, kill_process, test_kill_process};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UnixListener, UnixStream};
use tokio::process::Command;
use tokio::signal::unix::{SignalKind, signal as unix_signal};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use support::{ALPN_HTTP_1_1, ALPN_HTTP_2, Http3Client, TrustingClient};

struct TempDataDir {
    path: PathBuf,
}

impl TempDataDir {
    fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        let short = &Uuid::new_v4().simple().to_string()[..8];
        let path = env::temp_dir().join(format!("bs-{label}-{short}"));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDataDir {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("cleanup failed for {}: {err}", self.path.display());
        }
    }
}

struct FakeDaemon {
    shutdown: CancellationToken,
    attach_count: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl FakeDaemon {
    fn start(data_dir: &Path) -> Result<Self, Box<dyn Error>> {
        let run_dir = RunDirectory::new(data_dir);
        run_dir.create()?;
        let listener = UnixListener::bind(run_dir.socket_path())?;
        let shutdown = CancellationToken::new();
        let attach_count = Arc::new(AtomicUsize::new(0));
        let replace_notify = Arc::new(Notify::new());
        let task_shutdown = shutdown.clone();
        let task_attach_count = Arc::clone(&attach_count);
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = task_shutdown.cancelled() => break,
                    accepted = listener.accept() => match accepted {
                        Ok((stream, _)) => {
                            let conn_shutdown = task_shutdown.clone();
                            let count = Arc::clone(&task_attach_count);
                            let replace = Arc::clone(&replace_notify);
                            drop(tokio::spawn(handle_fake_daemon_conn(
                                stream,
                                conn_shutdown,
                                count,
                                replace,
                            )));
                        }
                        Err(_) => break,
                    }
                }
            }
        });
        Ok(Self {
            shutdown,
            attach_count,
            task,
        })
    }

    fn attach_count(&self) -> usize {
        self.attach_count.load(Ordering::SeqCst)
    }

    async fn stop(self) {
        self.shutdown.cancel();
        if let Err(err) = self.task.await {
            eprintln!("fake daemon task failed: {err}");
        }
    }
}

async fn handle_fake_daemon_conn(
    stream: UnixStream,
    shutdown: CancellationToken,
    attach_count: Arc<AtomicUsize>,
    replace_notify: Arc<Notify>,
) {
    let (read_half, write_half) = stream.into_split();
    let mut reader = FrameReader::new(read_half);
    let mut writer = FrameWriter::new(write_half);
    let Ok(Some(hello)) = reader.read::<ClientHello>().await else {
        return;
    };
    match hello {
        ClientHello::Rpc(RpcRequest::Ping) => {
            let pong = RpcResponse::Pong {
                protocol_version: Some(LEGACY_WIRE_COMPAT_VERSION),
                daemon_pid: std::process::id(),
                capabilities: Some(DaemonCapabilities::current_daemon().to_wire()),
                build_hash: Some(beamshift_server::build_info::DAEMON_BUILD_HASH.to_owned()),
            };
            if let Err(err) = writer.write(&pong).await {
                eprintln!("fake daemon pong write error: {err}");
            }
        }
        ClientHello::Rpc(RpcRequest::ListTabs { .. }) => {
            if let Err(err) = writer.write(&RpcResponse::Tabs(Vec::new())).await {
                eprintln!("fake daemon list_tabs write error: {err}");
            }
        }
        ClientHello::Rpc(RpcRequest::StopIfIdle) => {
            let reply = RpcResponse::StopIfIdle {
                stopped: false,
                active_sessions: 0,
            };
            if let Err(err) = writer.write(&reply).await {
                eprintln!("fake daemon stop_if_idle write error: {err}");
            }
        }
        ClientHello::AttachServer { .. } => {
            replace_notify.notify_waiters();
            let my_seq = attach_count.fetch_add(1, Ordering::SeqCst) + 1;
            let welcome = ServerEvent::Welcome {
                protocol_version: Some(LEGACY_WIRE_COMPAT_VERSION),
                daemon_pid: std::process::id(),
                capabilities: Some(DaemonCapabilities::current_daemon().to_wire()),
                build_hash: Some(beamshift_server::build_info::DAEMON_BUILD_HASH.to_owned()),
                live_tabs: Vec::new(),
                background_boots: Vec::new(),
                pending_host_commands: Vec::new(),
            };
            if writer.write(&welcome).await.is_err() {
                return;
            }
            loop {
                tokio::select! {
                    () = shutdown.cancelled() => break,
                    () = replace_notify.notified() => {
                        if attach_count.load(Ordering::SeqCst) > my_seq {
                            if let Err(err) = writer.write(&ServerEvent::Replaced).await {
                                eprintln!("fake daemon replaced write error: {err}");
                            }
                            break;
                        }
                    }
                    frame = reader.read_frame() => match frame {
                        Ok(None) | Err(_) => break,
                        Ok(Some(_)) => {}
                    }
                }
            }
        }
        _ => {}
    }
}

async fn fetch_health(addr: SocketAddr) -> Result<HealthStatus, Box<dyn Error + Send + Sync>> {
    let mut stream = TcpStream::connect(addr).await?;
    let request = format!("GET /health HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await?;
    stream.flush().await?;
    let mut response = Vec::new();
    let bytes_read = stream.read_to_end(&mut response).await?;
    if bytes_read == 0 {
        return Err("empty HTTP response from /health".into());
    }
    let text = String::from_utf8(response)?;
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or("malformed HTTP response without header separator")?;
    if !head.starts_with("HTTP/1.1 200") {
        return Err(format!("unexpected HTTP status line: {head}").into());
    }
    let health: HealthStatus = serde_json::from_str(body)?;
    Ok(health)
}

async fn read_http_response_from_stream(
    stream: &mut TcpStream,
) -> Result<(String, String), Box<dyn Error + Send + Sync>> {
    let mut buf = Vec::new();
    let header_end = loop {
        let mut chunk = [0_u8; 512];
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Err("EOF before HTTP headers completed".into());
        }
        buf.extend_from_slice(&chunk[..read]);
        if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8(buf[..header_end].to_vec())?;
    let content_length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("content-length") {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_length {
        let mut chunk = [0_u8; 512];
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..read]);
    }
    let body = String::from_utf8(buf[header_end..header_end + content_length].to_vec())?;
    Ok((head, body))
}

fn is_pid_alive(pid: u32) -> bool {
    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    let Some(pid) = Pid::from_raw(raw) else {
        return false;
    };
    test_kill_process(pid).is_ok()
}

async fn wait_for_pid_exit(pid: u32, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if !is_pid_alive(pid) {
            return true;
        }
        sleep(Duration::from_millis(50)).await;
    }
    !is_pid_alive(pid)
}

fn read_proc_env(pid: u32) -> Result<Vec<String>, Box<dyn Error>> {
    let raw = fs::read(format!("/proc/{pid}/environ"))?;
    Ok(raw
        .split(|&byte| byte == 0)
        .filter(|slice| !slice.is_empty())
        .map(|slice| String::from_utf8_lossy(slice).into_owned())
        .collect())
}

struct HealthProbeHandle {
    stop: Arc<AtomicBool>,
    task: JoinHandle<(usize, usize)>,
}

impl HealthProbeHandle {
    fn start(bound_addr: SocketAddr) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let task = tokio::spawn(async move {
            let mut ok_count = 0_usize;
            let mut err_count = 0_usize;
            while !stop_flag.load(Ordering::SeqCst) {
                match fetch_health(bound_addr).await {
                    Ok(_) => ok_count += 1,
                    Err(err) => {
                        eprintln!("probe /health error during handoff: {err}");
                        err_count += 1;
                    }
                }
                sleep(Duration::from_millis(10)).await;
            }
            (ok_count, err_count)
        });
        Self { stop, task }
    }

    async fn finish(self) -> Result<(usize, usize), Box<dyn Error>> {
        self.stop.store(true, Ordering::SeqCst);
        Ok(self.task.await?)
    }
}

async fn verify_failed_handoff_preserves_old_server(
    data_dir: &Path,
    client: &ControlClient,
    status_before: &beamshift_server::control::ServerStatus,
) -> Result<(), Box<dyn Error>> {
    let bad_binary = data_dir.join("failing-server.sh");
    fs::write(&bad_binary, b"#!/bin/sh\nexit 42\n")?;
    fs::set_permissions(&bad_binary, Permissions::from_mode(0o755))?;
    let failed_handoff = client
        .handoff(HandoffRequest {
            binary_path: bad_binary,
            args: Vec::new(),
            working_dir: data_dir.to_path_buf(),
            env: Vec::new(),
        })
        .await;
    assert!(matches!(
        failed_handoff,
        Err(ControlClientError::Server(
            ControlErrorWire::HandoffFailed { .. }
        ))
    ));

    let status_after_fail = client.status().await?;
    assert_eq!(status_after_fail.pid, status_before.pid);
    assert_eq!(status_after_fail.boot_id, status_before.boot_id);
    let health_after_fail = fetch_health(status_before.bound_addr)
        .await
        .map_err(|err| format!("/health after failed handoff failed: {err}"))?;
    assert_eq!(
        health_after_fail.boot_id.as_deref(),
        Some(status_before.boot_id.as_str())
    );
    Ok(())
}

async fn verify_occupied_port_handoff_preserves_old_server(
    server_bin: &Path,
    data_dir: &Path,
    client: &ControlClient,
    status_before: &beamshift_server::control::ServerStatus,
) -> Result<(), Box<dyn Error>> {
    let occupied_listener =
        StdTcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))?;
    let occupied_addr = occupied_listener.local_addr()?;
    let occupied_output = timeout(
        Duration::from_secs(30),
        Command::new(server_bin)
            .arg("--bind")
            .arg(occupied_addr.to_string())
            .arg("--data-dir")
            .arg(data_dir)
            .stdin(Stdio::null())
            .output(),
    )
    .await??;
    assert!(
        !occupied_output.status.success(),
        "handoff targeting an occupied port must fail"
    );
    let occupied_stderr = String::from_utf8_lossy(&occupied_output.stderr);
    let occupied_stderr_lower = occupied_stderr.to_ascii_lowercase();
    assert!(
        occupied_stderr_lower.contains("in use") || occupied_stderr_lower.contains("eaddrinuse"),
        "expected OS address-in-use cause in handoff stderr, got: {occupied_stderr}"
    );
    drop(occupied_listener);

    let status_after_occupied = client.status().await?;
    assert_eq!(status_after_occupied.pid, status_before.pid);
    assert_eq!(status_after_occupied.boot_id, status_before.boot_id);
    let health_after_occupied = fetch_health(status_before.bound_addr)
        .await
        .map_err(|err| format!("/health after occupied-port handoff failure failed: {err}"))?;
    assert_eq!(
        health_after_occupied.boot_id.as_deref(),
        Some(status_before.boot_id.as_str())
    );
    Ok(())
}

async fn mint_session_cookie(
    client: &ControlClient,
    bound_addr: SocketAddr,
) -> Result<String, Box<dyn Error>> {
    let authorized = client
        .authorize(AuthorizeRequest {
            role: String::from("owner"),
            label: Some(String::from("handoff-test")),
            ttl_mins: Some(5),
            permanent: false,
            url_override: None,
        })
        .await?;
    let mut stream = TcpStream::connect(bound_addr).await?;
    let req = format!(
        "GET /auth/redeem?token={} HTTP/1.1\r\nHost: {bound_addr}\r\nConnection: close\r\n\r\n",
        authorized.token
    );
    stream.write_all(req.as_bytes()).await?;
    stream.flush().await?;
    let (head, body) = read_http_response_from_stream(&mut stream)
        .await
        .map_err(|err| format!("auth redeem failed: {err}"))?;
    drop(body);
    let cookie = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("set-cookie") {
                value.trim().split(';').next().map(ToOwned::to_owned)
            } else {
                None
            }
        })
        .ok_or_else(|| format!("missing Set-Cookie header in redeem response: {head}"))?;
    Ok(cookie)
}

async fn start_inflight_keepalive_request(
    client: &ControlClient,
    bound_addr: SocketAddr,
    expected_boot_id: &str,
) -> Result<JoinHandle<Result<(String, String), Box<dyn Error + Send + Sync>>>, Box<dyn Error>> {
    let cookie = mint_session_cookie(client, bound_addr).await?;
    let mut keep_alive_stream = TcpStream::connect(bound_addr).await?;
    let ka_first =
        format!("GET /health HTTP/1.1\r\nHost: {bound_addr}\r\nConnection: keep-alive\r\n\r\n");
    keep_alive_stream.write_all(ka_first.as_bytes()).await?;
    keep_alive_stream.flush().await?;
    let (ka_head_1, ka_body_1) = read_http_response_from_stream(&mut keep_alive_stream)
        .await
        .map_err(|err| format!("keep-alive initial request failed: {err}"))?;
    assert!(ka_head_1.starts_with("HTTP/1.1 200"));
    let ka_health_1: HealthStatus = serde_json::from_str(&ka_body_1)?;
    assert_eq!(ka_health_1.boot_id.as_deref(), Some(expected_boot_id));

    let slow_body_part_1 = b"{\"name\":\"";
    let slow_body_part_2 = b"\",\"root_path\":\"\"}";
    let total_len = slow_body_part_1.len() + slow_body_part_2.len();
    let inflight_headers = format!(
        "POST /api/projects HTTP/1.1\r\nHost: {bound_addr}\r\nCookie: {cookie}\r\nContent-Type: application/json\r\nContent-Length: {total_len}\r\nConnection: keep-alive\r\n\r\n"
    );
    keep_alive_stream
        .write_all(inflight_headers.as_bytes())
        .await?;
    keep_alive_stream.write_all(slow_body_part_1).await?;
    keep_alive_stream.flush().await?;

    Ok(tokio::spawn(async move {
        sleep(Duration::from_millis(250)).await;
        keep_alive_stream.write_all(slow_body_part_2).await?;
        keep_alive_stream.flush().await?;
        read_http_response_from_stream(&mut keep_alive_stream).await
    }))
}

fn verify_child_env_and_cwd(
    new_pid: u32,
    expected_env_entry: &str,
    expected_cwd: &Path,
) -> Result<(), Box<dyn Error>> {
    let child_env = read_proc_env(new_pid)?;
    assert!(
        child_env.iter().any(|entry| entry == expected_env_entry),
        "replacement process did not inherit caller env var {expected_env_entry}"
    );
    let child_cwd = fs::read_link(format!("/proc/{new_pid}/cwd"))?;
    assert_eq!(child_cwd, expected_cwd);
    Ok(())
}

fn create_rebuilt_server_copy(server_bin: &Path, dir: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let rebuilt_bin = dir.join("beamshift-server-rebuilt");
    let copied_bytes = fs::copy(server_bin, &rebuilt_bin)?;
    assert!(copied_bytes > 0);
    let mut file = fs::OpenOptions::new().append(true).open(&rebuilt_bin)?;
    file.write_all(b"\nbeamshift-rebuilt-binary-test\n")?;
    file.flush()?;
    drop(file);
    fs::set_permissions(&rebuilt_bin, Permissions::from_mode(0o755))?;
    Ok(rebuilt_bin)
}

async fn start_initial_server(
    server_bin: &Path,
    data_dir: &Path,
) -> Result<(ControlClient, beamshift_server::control::ServerStatus), Box<dyn Error>> {
    let start_output = timeout(
        Duration::from_secs(30),
        Command::new(server_bin)
            .arg("--bind")
            .arg("127.0.0.1:0")
            .arg("--nix-bin")
            .arg("/bin/false")
            .arg("--data-dir")
            .arg(data_dir)
            .stdin(Stdio::null())
            .output(),
    )
    .await??;
    assert!(
        start_output.status.success(),
        "initial server launch failed: stdout={} stderr={}",
        String::from_utf8_lossy(&start_output.stdout),
        String::from_utf8_lossy(&start_output.stderr),
    );
    let client = ControlClient::for_data_dir(data_dir);
    let status = client.status().await?;
    let health = fetch_health(status.bound_addr)
        .await
        .map_err(|err| format!("initial /health failed: {err}"))?;
    assert_eq!(health.boot_id.as_deref(), Some(status.boot_id.as_str()));
    Ok((client, status))
}

async fn verify_same_binary_launch_skips_handoff(
    server_bin: &Path,
    data_dir: &Path,
    client: &ControlClient,
    status_before: &beamshift_server::control::ServerStatus,
) -> Result<(), Box<dyn Error>> {
    let skip_output = timeout(
        Duration::from_secs(30),
        Command::new(server_bin)
            .arg("--foreground")
            .arg("--nix-bin")
            .arg("/bin/false")
            .arg("--data-dir")
            .arg(data_dir)
            .stdin(Stdio::null())
            .output(),
    )
    .await??;
    let skip_stdout = String::from_utf8_lossy(&skip_output.stdout);
    let skip_stderr = String::from_utf8_lossy(&skip_output.stderr);
    assert!(
        skip_output.status.success(),
        "same-binary launch should exit 0: stdout={skip_stdout} stderr={skip_stderr}"
    );
    assert!(
        skip_stdout.contains("already running the same version"),
        "expected skip notice in stdout, got: {skip_stdout}"
    );
    assert!(
        skip_stdout.contains(&format!("pid {}", status_before.pid)),
        "expected running PID in stdout, got: {skip_stdout}"
    );
    assert!(!skip_stdout.contains("handed off cleanly"));

    let status_after = client.status().await?;
    assert_eq!(status_after.pid, status_before.pid);
    assert_eq!(status_after.boot_id, status_before.boot_id);
    let health_after = fetch_health(status_before.bound_addr)
        .await
        .map_err(|err| format!("/health after skipped handoff failed: {err}"))?;
    assert_eq!(
        health_after.boot_id.as_deref(),
        Some(status_before.boot_id.as_str())
    );
    Ok(())
}

#[tokio::test]
async fn end_to_end_self_handoff_preserves_listener_env_keepalive_and_recovers_from_failures()
-> Result<(), Box<dyn Error>> {
    let temp = TempDataDir::new("e2e")?;
    let fake_daemon = FakeDaemon::start(&temp.path)?;
    let server_bin = PathBuf::from(env!("CARGO_BIN_EXE_beamshift"));
    let (client, status_before) = start_initial_server(&server_bin, &temp.path).await?;
    let bound_addr = status_before.bound_addr;

    verify_same_binary_launch_skips_handoff(&server_bin, &temp.path, &client, &status_before)
        .await?;
    assert_eq!(fake_daemon.attach_count(), 1);

    let rebuilt_bin = create_rebuilt_server_copy(&server_bin, &temp.path)?;
    verify_failed_handoff_preserves_old_server(&temp.path, &client, &status_before).await?;
    verify_occupied_port_handoff_preserves_old_server(
        &server_bin,
        &temp.path,
        &client,
        &status_before,
    )
    .await?;

    let inflight_task =
        start_inflight_keepalive_request(&client, bound_addr, &status_before.boot_id).await?;
    let handoff_cwd = temp.path.join("handoff-caller-cwd");
    fs::create_dir_all(&handoff_cwd)?;
    let expected_cwd = fs::canonicalize(&handoff_cwd)?;
    let marker_env_key = "BEAMSHIFT_TEST_HANDOFF_MARKER";
    let marker_env_val = "nix-env-propagated-v2";

    let probe = HealthProbeHandle::start(bound_addr);
    let handoff_output = timeout(
        Duration::from_secs(45),
        Command::new(&rebuilt_bin)
            .current_dir(&handoff_cwd)
            .env(marker_env_key, marker_env_val)
            .arg("--foreground")
            .arg("--nix-bin")
            .arg("/bin/false")
            .arg("--data-dir")
            .arg(&temp.path)
            .stdin(Stdio::null())
            .output(),
    )
    .await??;
    let (probe_ok, probe_err) = probe.finish().await?;

    let (inflight_head, inflight_body) = inflight_task
        .await?
        .map_err(|err| format!("in-flight keep-alive request failed across handoff: {err}"))?;
    drop(inflight_body);
    assert!(inflight_head.starts_with("HTTP/1.1 "));

    let handoff_stdout = String::from_utf8_lossy(&handoff_output.stdout);
    let handoff_stderr = String::from_utf8_lossy(&handoff_output.stderr);
    assert!(
        handoff_output.status.success(),
        "self-handoff launch failed: stdout={handoff_stdout} stderr={handoff_stderr}"
    );
    assert!(handoff_stdout.contains("handed off cleanly"));
    assert!(probe_ok > 0);
    assert_eq!(probe_err, 0, "zero connections should drop during handoff");

    let status_after = client.status().await?;
    assert_ne!(status_after.pid, status_before.pid);
    assert_ne!(status_after.boot_id, status_before.boot_id);
    assert_eq!(status_after.bound_addr, bound_addr);
    assert!(handoff_stdout.contains(&format!("new pid {}", status_after.pid)));
    verify_child_env_and_cwd(
        status_after.pid,
        &format!("{marker_env_key}={marker_env_val}"),
        &expected_cwd,
    )?;

    let health_after = fetch_health(bound_addr)
        .await
        .map_err(|err| format!("post-handoff /health failed: {err}"))?;
    assert_eq!(
        health_after.boot_id.as_deref(),
        Some(status_after.boot_id.as_str())
    );
    assert!(wait_for_pid_exit(status_before.pid, Duration::from_secs(10)).await);
    assert!(fake_daemon.attach_count() >= 2);

    verify_same_binary_launch_skips_handoff(&rebuilt_bin, &temp.path, &client, &status_after)
        .await?;

    client.stop().await?;
    assert!(wait_for_pid_exit(status_after.pid, Duration::from_secs(10)).await);
    fake_daemon.stop().await;
    Ok(())
}

async fn run_same_binary_launch(
    server_bin: &Path,
    data_dir: &Path,
    flake_env: &str,
    extra_args: &[String],
    expected_stdout_substr: &str,
    label: &str,
) -> Result<(), Box<dyn Error>> {
    let output = timeout(
        Duration::from_secs(45),
        Command::new(server_bin)
            .env("BEAMSHIFT_AGENTIC_VM_FLAKE", flake_env)
            .arg("--foreground")
            .arg("--nix-bin")
            .arg("/bin/false")
            .arg("--data-dir")
            .arg(data_dir)
            .args(extra_args)
            .stdin(Stdio::null())
            .output(),
    )
    .await??;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "{label} failed: stdout={stdout} stderr={stderr}"
    );
    assert!(
        stdout.contains(expected_stdout_substr),
        "{label} expected {expected_stdout_substr:?} in stdout, got: {stdout}"
    );
    Ok(())
}

async fn verify_same_binary_tls_and_bind_handoffs(
    server_bin: &Path,
    data_dir: &Path,
    client: &ControlClient,
    flake_env: &str,
    previous_pid: u32,
) -> Result<u32, Box<dyn Error>> {
    let tls_args = vec![String::from("--tls")];
    run_same_binary_launch(
        server_bin,
        data_dir,
        flake_env,
        &tls_args,
        "handed off cleanly",
        "enable --tls handoff",
    )
    .await?;
    let after_tls = client.status().await?;
    assert_ne!(after_tls.pid, previous_pid);
    assert_ne!(after_tls.tls_mode, TlsMode::Disabled);
    assert!(wait_for_pid_exit(previous_pid, Duration::from_secs(10)).await);

    run_same_binary_launch(
        server_bin,
        data_dir,
        flake_env,
        &tls_args,
        "already running the same version",
        "matching --tls relaunch",
    )
    .await?;
    assert_eq!(client.status().await?.pid, after_tls.pid);

    let wildcard = SocketAddr::new(
        IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        after_tls.bound_addr.port(),
    );
    let rebind_args = vec![
        String::from("--tls"),
        String::from("--bind"),
        wildcard.to_string(),
    ];
    run_same_binary_launch(
        server_bin,
        data_dir,
        flake_env,
        &rebind_args,
        "handed off cleanly",
        "changed --bind handoff",
    )
    .await?;
    let after_rebind = client.status().await?;
    assert_ne!(after_rebind.pid, after_tls.pid);
    assert_eq!(after_rebind.bound_addr, wildcard);
    assert_ne!(after_rebind.tls_mode, TlsMode::Disabled);
    assert!(wait_for_pid_exit(after_tls.pid, Duration::from_secs(10)).await);

    run_same_binary_launch(
        server_bin,
        data_dir,
        flake_env,
        &[],
        "handed off cleanly",
        "disable --tls handoff",
    )
    .await?;
    let after_http = client.status().await?;
    assert_ne!(after_http.pid, after_rebind.pid);
    assert_eq!(after_http.tls_mode, TlsMode::Disabled);
    assert!(wait_for_pid_exit(after_rebind.pid, Duration::from_secs(10)).await);
    Ok(after_http.pid)
}

#[tokio::test]
async fn same_binary_hands_off_on_wrapper_env_or_launch_flag_change() -> Result<(), Box<dyn Error>>
{
    let temp = TempDataDir::new("env-flags")?;
    let fake_daemon = FakeDaemon::start(&temp.path)?;
    let server_bin = PathBuf::from(env!("CARGO_BIN_EXE_beamshift"));
    let flake_v1 = "/nix/store/fake-agentic-vm-v1";
    let flake_v2 = "/nix/store/fake-agentic-vm-v2";

    let started = timeout(
        Duration::from_secs(30),
        Command::new(&server_bin)
            .env("BEAMSHIFT_AGENTIC_VM_FLAKE", flake_v1)
            .args(["--bind", "127.0.0.1:0", "--nix-bin", "/bin/false"])
            .arg("--data-dir")
            .arg(&temp.path)
            .stdin(Stdio::null())
            .output(),
    )
    .await??;
    assert!(
        started.status.success(),
        "initial server launch failed: stdout={} stderr={}",
        String::from_utf8_lossy(&started.stdout),
        String::from_utf8_lossy(&started.stderr)
    );
    let client = ControlClient::for_data_dir(&temp.path);
    let first = client.status().await?;
    assert_eq!(first.tls_mode, TlsMode::Disabled);
    assert!(first.runtime_env_sha256.is_some());

    run_same_binary_launch(
        &server_bin,
        &temp.path,
        flake_v1,
        &[],
        "already running the same version",
        "matching v1 relaunch",
    )
    .await?;
    let after_skip_1 = client.status().await?;
    assert_eq!(
        (after_skip_1.pid, after_skip_1.boot_id.as_str()),
        (first.pid, first.boot_id.as_str())
    );

    run_same_binary_launch(
        &server_bin,
        &temp.path,
        flake_v2,
        &[],
        "handed off cleanly",
        "wrapper env change handoff",
    )
    .await?;
    let after_env = client.status().await?;
    assert_ne!(after_env.pid, first.pid);
    assert_ne!(after_env.boot_id, first.boot_id);
    assert_ne!(after_env.runtime_env_sha256, first.runtime_env_sha256);
    assert_eq!(after_env.bound_addr, first.bound_addr);
    let after_env_proc = read_proc_env(after_env.pid)?;
    assert!(
        after_env_proc
            .iter()
            .any(|entry| entry == &format!("BEAMSHIFT_AGENTIC_VM_FLAKE={flake_v2}")),
        "handed-off server did not receive updated BEAMSHIFT_AGENTIC_VM_FLAKE"
    );
    assert!(wait_for_pid_exit(first.pid, Duration::from_secs(10)).await);

    run_same_binary_launch(
        &server_bin,
        &temp.path,
        flake_v2,
        &[],
        "already running the same version",
        "matching v2 relaunch",
    )
    .await?;
    assert_eq!(client.status().await?.pid, after_env.pid);

    let final_pid = verify_same_binary_tls_and_bind_handoffs(
        &server_bin,
        &temp.path,
        &client,
        flake_v2,
        after_env.pid,
    )
    .await?;

    client.stop().await?;
    assert!(wait_for_pid_exit(final_pid, Duration::from_secs(10)).await);
    fake_daemon.stop().await;
    Ok(())
}

async fn wait_until_listening(address: SocketAddr, limit: Duration) -> bool {
    timeout(limit, async {
        while TcpStream::connect(address).await.is_err() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .is_ok()
}

async fn http3_boot_id(client: &mut Http3Client) -> Result<Option<String>, Box<dyn Error>> {
    let (_response, body) = client.get("/health").await?;
    let health: HealthStatus = serde_json::from_slice(&body)?;
    Ok(health.boot_id)
}

async fn verify_https_transports(
    client: &TrustingClient,
    address: SocketAddr,
    boot_id: &str,
) -> Result<Http3Client, Box<dyn Error>> {
    let tls = client
        .connect_tls(address, &[ALPN_HTTP_2, ALPN_HTTP_1_1])
        .await?;
    assert_eq!(tls.get_ref().1.alpn_protocol(), Some(ALPN_HTTP_2));
    let mut http3 = client.connect_http3(address).await?;
    assert_eq!(http3_boot_id(&mut http3).await?.as_deref(), Some(boot_id));
    Ok(http3)
}

fn tls_handoff_request(server_bin: &Path, data_dir: &Path, bind: SocketAddr) -> HandoffRequest {
    HandoffRequest {
        binary_path: server_bin.to_path_buf(),
        args: vec![
            String::from("--tls"),
            String::from("--bind"),
            bind.to_string(),
            String::from("--nix-bin"),
            String::from("/bin/false"),
            String::from("--data-dir"),
            data_dir.display().to_string(),
        ],
        working_dir: data_dir.to_path_buf(),
        env: env::vars().collect(),
    }
}

#[tokio::test]
async fn tls_self_handoff_keeps_http3_across_failure_transfer_and_rebind()
-> Result<(), Box<dyn Error>> {
    let temp = TempDataDir::new("tls")?;
    let fake_daemon = FakeDaemon::start(&temp.path)?;
    let server_bin = PathBuf::from(env!("CARGO_BIN_EXE_beamshift"));
    let started = timeout(
        Duration::from_secs(30),
        Command::new(&server_bin)
            .args(["--tls", "--bind", "127.0.0.1:0", "--nix-bin", "/bin/false"])
            .arg("--data-dir")
            .arg(&temp.path)
            .stdin(Stdio::null())
            .output(),
    )
    .await??;
    assert!(
        started.status.success(),
        "TLS server launch failed: {}",
        String::from_utf8_lossy(&started.stderr)
    );
    let control = ControlClient::for_data_dir(&temp.path);
    let first = control.status().await?;
    let address = first.bound_addr;
    let client = TrustingClient::for_data_dir(&temp.path)?;
    drop(verify_https_transports(&client, address, &first.boot_id).await?);

    let unassignable = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), address.port());
    let failed = control
        .handoff(tls_handoff_request(&server_bin, &temp.path, unassignable))
        .await;
    assert!(matches!(
        failed,
        Err(ControlClientError::Server(
            ControlErrorWire::HandoffFailed { .. }
        ))
    ));
    assert!(wait_until_listening(address, Duration::from_secs(10)).await);
    let open_http3 = verify_https_transports(&client, address, &first.boot_id).await?;

    let second_pid = control
        .handoff(tls_handoff_request(&server_bin, &temp.path, address))
        .await?;
    let second = control.status().await?;
    assert_eq!((second.pid, second.bound_addr), (second_pid, address));
    assert_ne!(second.boot_id, first.boot_id);
    let closed = open_http3.closed_by_server().await?;
    assert!(matches!(
        closed,
        quinn::ConnectionError::ApplicationClosed(_)
    ));
    let client = TrustingClient::for_data_dir(&temp.path)?;
    for _ in 0..10 {
        drop(verify_https_transports(&client, address, &second.boot_id).await?);
    }
    assert!(wait_for_pid_exit(first.pid, Duration::from_secs(20)).await);

    let wildcard = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), address.port());
    let third_pid = control
        .handoff(tls_handoff_request(&server_bin, &temp.path, wildcard))
        .await?;
    let third = control.status().await?;
    assert_eq!((third.pid, third.bound_addr), (third_pid, wildcard));
    let client = TrustingClient::for_data_dir(&temp.path)?;
    drop(verify_https_transports(&client, address, &third.boot_id).await?);

    control.stop().await?;
    assert!(wait_for_pid_exit(third.pid, Duration::from_secs(20)).await);
    fake_daemon.stop().await;
    Ok(())
}

struct FakeDaemonChildProfile {
    capabilities: Option<Vec<DaemonCapability>>,
    reported_hash: Option<String>,
    fake_tabs: Vec<TabMetaWire>,
}

async fn handle_fake_daemon_child_stream(
    mut stream: UnixStream,
    profile: &FakeDaemonChildProfile,
    stop: &CancellationToken,
) -> Result<(), Box<dyn Error>> {
    let (read_half, write_half) = stream.split();
    let mut reader = FrameReader::new(read_half);
    let mut writer = FrameWriter::new(write_half);
    if let Ok(Some(ClientHello::Rpc(request))) = reader.read::<ClientHello>().await {
        match request {
            RpcRequest::Ping => {
                let pong = RpcResponse::Pong {
                    protocol_version: Some(LEGACY_WIRE_COMPAT_VERSION),
                    daemon_pid: std::process::id(),
                    capabilities: profile.capabilities.clone(),
                    build_hash: profile.reported_hash.clone(),
                };
                writer.write(&pong).await?;
            }
            RpcRequest::ListTabs { .. } => {
                writer
                    .write(&RpcResponse::Tabs(profile.fake_tabs.clone()))
                    .await?;
            }
            RpcRequest::OpenTab { tab_id, .. } => {
                let opened = TabMetaWire {
                    id: tab_id,
                    owner: TabOwnerWire::Project {
                        project_id: String::from("proj-vm"),
                    },
                    kind: TabKindWire::Vm,
                    label: String::from("Fresh VM"),
                    entrypoint: None,
                    vm_id: Some(String::from("vm-fresh")),
                    workdir: Some(String::from("/tmp/work")),
                    title: None,
                    state: TabStateWire::Running,
                    created_at: 2,
                };
                writer.write(&RpcResponse::OpenedTab(opened)).await?;
            }
            RpcRequest::StopIfIdle => {
                let active_sessions = profile.fake_tabs.len();
                let reply = RpcResponse::StopIfIdle {
                    stopped: active_sessions == 0,
                    active_sessions,
                };
                writer.write(&reply).await?;
                if active_sessions == 0 {
                    stop.cancel();
                }
            }
            _ => {}
        }
    }
    Ok(())
}

#[tokio::test]
async fn fake_daemon_child_entrypoint() -> Result<(), Box<dyn Error>> {
    let Ok(data_dir) = env::var("BEAMSHIFT_FAKE_DAEMON_DATA_DIR") else {
        return Ok(());
    };
    let build_hash = env::var("BEAMSHIFT_FAKE_DAEMON_HASH")?;
    let is_legacy = env::var("BEAMSHIFT_FAKE_DAEMON_LEGACY").is_ok_and(|v| v == "1");
    let active_tabs: usize = env::var("BEAMSHIFT_FAKE_DAEMON_ACTIVE_TABS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let lock_hold_ms: u64 = env::var("BEAMSHIFT_FAKE_DAEMON_LOCK_HOLD_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);

    let run_dir = RunDirectory::new(Path::new(&data_dir));
    run_dir.create()?;
    let lock_file = run_dir.open_lock()?;
    if lock_file.try_lock().is_err() {
        eprintln!("fake daemon failed to acquire lockfile (already locked)");
        std::process::exit(11);
    }
    let socket_path = run_dir.socket_path();
    if socket_path.exists() {
        fs::remove_file(&socket_path)?;
    }
    let listener = UnixListener::bind(&socket_path)?;
    let mut sigterm = unix_signal(SignalKind::terminate())?;

    let profile = FakeDaemonChildProfile {
        capabilities: (!is_legacy).then(|| DaemonCapabilities::current_daemon().to_wire()),
        reported_hash: (!is_legacy).then_some(build_hash),
        fake_tabs: (0..active_tabs)
            .map(|idx| TabMetaWire {
                id: format!("legacy-tab-{idx}"),
                owner: TabOwnerWire::Project {
                    project_id: String::from("proj-legacy"),
                },
                kind: TabKindWire::Vm,
                label: format!("Legacy VM {idx}"),
                entrypoint: None,
                vm_id: Some(format!("vm-legacy-{idx}")),
                workdir: Some(String::from("/tmp/work")),
                title: None,
                state: TabStateWire::Running,
                created_at: 1,
            })
            .collect(),
    };

    let ready = DaemonReady {
        protocol_version: Some(LEGACY_WIRE_COMPAT_VERSION),
        daemon_pid: std::process::id(),
        capabilities: profile.capabilities.clone(),
        build_hash: profile.reported_hash.clone(),
    };
    let mut line = serde_json::to_vec(&ready)?;
    line.push(b'\n');
    let ready_path =
        env::var("BEAMSHIFT_FAKE_DAEMON_READY_PATH").unwrap_or_else(|_| String::from("/dev/fd/3"));
    let mut ready_out = fs::OpenOptions::new().write(true).open(&ready_path)?;
    ready_out.write_all(&line)?;
    ready_out.flush()?;
    drop(ready_out);

    let stop = CancellationToken::new();
    loop {
        tokio::select! {
            () = stop.cancelled() => break,
            _ = sigterm.recv() => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => handle_fake_daemon_child_stream(stream, &profile, &stop).await?,
                Err(_) => break,
            }
        }
    }

    drop(listener);
    if socket_path.exists() {
        fs::remove_file(&socket_path)?;
    }
    if lock_hold_ms > 0 {
        sleep(Duration::from_millis(lock_hold_ms)).await;
    }
    lock_file.unlock()?;
    drop(lock_file);
    Ok(())
}

fn write_fake_daemon_wrapper_with_options(
    dir: &Path,
    name: &str,
    hash: &str,
    lock_hold_ms: u64,
    legacy: bool,
    active_tabs: usize,
) -> Result<PathBuf, Box<dyn Error>> {
    let exe = env::current_exe()?;
    let script_path = dir.join(name);
    let legacy_flag = if legacy { "1" } else { "0" };
    let script = format!(
        "#!/bin/sh\n\
         DATA_DIR=\"\"\n\
         while [ $# -gt 0 ]; do\n\
           if [ \"$1\" = \"--data-dir\" ]; then\n\
             DATA_DIR=\"$2\"\n\
             shift 2\n\
           else\n\
             shift\n\
           fi\n\
         done\n\
         exec 3>&1\n\
         exec 1>&2\n\
         export BEAMSHIFT_FAKE_DAEMON_DATA_DIR=\"$DATA_DIR\"\n\
         export BEAMSHIFT_FAKE_DAEMON_HASH=\"{hash}\"\n\
         export BEAMSHIFT_FAKE_DAEMON_LEGACY=\"{legacy_flag}\"\n\
         export BEAMSHIFT_FAKE_DAEMON_ACTIVE_TABS=\"{active_tabs}\"\n\
         export BEAMSHIFT_FAKE_DAEMON_LOCK_HOLD_MS=\"{lock_hold_ms}\"\n\
         export BEAMSHIFT_FAKE_DAEMON_READY_PATH=\"/dev/fd/3\"\n\
         exec \"{}\" --exact fake_daemon_child_entrypoint --nocapture\n",
        exe.display()
    );
    fs::write(&script_path, script)?;
    fs::set_permissions(&script_path, Permissions::from_mode(0o755))?;
    Ok(script_path)
}

fn write_fake_daemon_wrapper(
    dir: &Path,
    name: &str,
    hash: &str,
    lock_hold_ms: u64,
) -> Result<PathBuf, Box<dyn Error>> {
    write_fake_daemon_wrapper_with_options(dir, name, hash, lock_hold_ms, false, 0)
}

#[tokio::test]
async fn real_daemon_rollout_backend_replaces_idle_daemon_and_waits_for_lock_release()
-> Result<(), Box<dyn Error>> {
    let temp = TempDataDir::new("rollout-real")?;
    let daemon_v1_bin = write_fake_daemon_wrapper(&temp.path, "fake-daemon-v1.sh", "hash-v1", 200)?;
    let daemon_v2_bin = write_fake_daemon_wrapper(&temp.path, "fake-daemon-v2.sh", "hash-v2", 0)?;

    let test_toolchain = || VmToolchainWire {
        agentic_vm_flake: None,
        vm_flake_attr: None,
        launcher_bin: None,
        attach_bin: None,
        manager_bin: None,
        nix_bin: PathBuf::from("nix"),
    };

    let client_v1 =
        DaemonClient::connect_or_spawn(temp.path.clone(), daemon_v1_bin, test_toolchain()).await?;
    let v1_pid = client_v1
        .daemon_pid()
        .ok_or("expected running v1 daemon PID")?;
    assert_eq!(client_v1.daemon_build_hash().as_deref(), Some("hash-v1"));

    let client_for_v2 = Arc::new(
        DaemonClient::connect_or_spawn(temp.path.clone(), daemon_v2_bin, test_toolchain()).await?,
    );
    assert_eq!(client_for_v2.daemon_pid(), Some(v1_pid));
    assert_eq!(
        client_for_v2.daemon_build_hash().as_deref(),
        Some("hash-v1")
    );

    let backend = Arc::new(DaemonRolloutBackend::new(
        Arc::clone(&client_for_v2),
        "hash-v2",
    ));
    let coordinator = Arc::new(ComponentRolloutCoordinator::new(vec![
        backend as Arc<dyn ComponentRolloutBackend>,
    ]));
    let shutdown = CancellationToken::new();
    let rollout_task = coordinator.spawn(shutdown.clone());

    let updated = timeout(Duration::from_secs(15), async {
        loop {
            if client_for_v2.daemon_build_hash().as_deref() == Some("hash-v2")
                && coordinator
                    .reports()
                    .first()
                    .is_some_and(|report| report.status == ComponentRolloutState::UpToDate)
            {
                break;
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    shutdown.cancel();
    rollout_task.await?;
    assert!(
        updated.is_ok(),
        "real DaemonRolloutBackend failed to update running_daemon_hash to hash-v2: {:?}",
        coordinator.reports()
    );

    let v2_pid = client_for_v2
        .daemon_pid()
        .ok_or("expected running v2 daemon PID")?;
    assert_ne!(v2_pid, v1_pid);
    assert!(
        wait_for_pid_exit(v1_pid, Duration::from_secs(5)).await,
        "v1 daemon pid {v1_pid} should have exited"
    );

    let stop_outcome = client_for_v2.stop_if_idle().await?;
    assert_eq!(
        stop_outcome,
        beamshift_daemon_protocol::client::DaemonStopOutcome::Stopped
    );
    assert!(
        wait_for_pid_exit(v2_pid, Duration::from_secs(5)).await,
        "v2 daemon pid {v2_pid} did not exit after cleanup stop"
    );
    Ok(())
}

#[tokio::test]
async fn legacy_idle_daemon_without_graceful_stop_is_verified_terminated_and_replaced()
-> Result<(), Box<dyn Error>> {
    let temp = TempDataDir::new("rollout-legacy-idle")?;
    let legacy_bin = write_fake_daemon_wrapper_with_options(
        &temp.path,
        "fake-daemon-legacy.sh",
        "legacy-ignored",
        0,
        true,
        0,
    )?;
    let modern_bin = write_fake_daemon_wrapper(&temp.path, "fake-daemon-modern.sh", "hash-v2", 0)?;

    let test_toolchain = || VmToolchainWire {
        agentic_vm_flake: Some(String::from("github:example/agentic-vm")),
        vm_flake_attr: Some(String::from("multi")),
        launcher_bin: None,
        attach_bin: None,
        manager_bin: None,
        nix_bin: PathBuf::from("nix"),
    };

    let legacy_client =
        DaemonClient::connect_or_spawn(temp.path.clone(), legacy_bin, test_toolchain()).await?;
    let legacy_pid = legacy_client
        .daemon_pid()
        .ok_or("expected running legacy daemon PID")?;
    assert!(!legacy_client.supports(DaemonCapability::GracefulStop));
    assert!(!legacy_client.supports(DaemonCapability::VmToolchain));
    assert_eq!(legacy_client.daemon_build_hash(), None);

    let upgraded_client = Arc::new(
        DaemonClient::connect_or_spawn(temp.path.clone(), modern_bin, test_toolchain()).await?,
    );
    assert_eq!(upgraded_client.daemon_pid(), Some(legacy_pid));
    assert!(!upgraded_client.supports(DaemonCapability::GracefulStop));

    let backend = Arc::new(DaemonRolloutBackend::new(
        Arc::clone(&upgraded_client),
        "hash-v2",
    ));
    let coordinator = Arc::new(ComponentRolloutCoordinator::new(vec![
        backend as Arc<dyn ComponentRolloutBackend>,
    ]));
    coordinator.reconcile_now().await;

    assert_eq!(
        upgraded_client.daemon_build_hash().as_deref(),
        Some("hash-v2")
    );
    assert!(upgraded_client.supports(DaemonCapability::GracefulStop));
    assert!(upgraded_client.supports(DaemonCapability::VmToolchain));
    assert_eq!(
        coordinator.reports().first().map(|r| &r.status),
        Some(&ComponentRolloutState::UpToDate)
    );

    let new_pid = upgraded_client
        .daemon_pid()
        .ok_or("expected modern daemon PID")?;
    assert_ne!(new_pid, legacy_pid);
    assert!(
        wait_for_pid_exit(legacy_pid, Duration::from_secs(5)).await,
        "idle legacy daemon pid {legacy_pid} should have exited"
    );

    let stop_outcome = upgraded_client.stop_if_idle().await?;
    assert_eq!(
        stop_outcome,
        beamshift_daemon_protocol::client::DaemonStopOutcome::Stopped
    );
    assert!(wait_for_pid_exit(new_pid, Duration::from_secs(5)).await);
    Ok(())
}

#[tokio::test]
async fn legacy_busy_daemon_is_deferred_never_killed_and_blocks_vm_launch()
-> Result<(), Box<dyn Error>> {
    let temp = TempDataDir::new("rollout-legacy-busy")?;
    let legacy_bin = write_fake_daemon_wrapper_with_options(
        &temp.path,
        "fake-daemon-legacy-busy.sh",
        "legacy-ignored",
        0,
        true,
        2,
    )?;
    let modern_bin = write_fake_daemon_wrapper(&temp.path, "fake-daemon-modern.sh", "hash-v2", 0)?;

    let test_toolchain = || VmToolchainWire {
        agentic_vm_flake: Some(String::from("github:example/agentic-vm")),
        vm_flake_attr: None,
        launcher_bin: None,
        attach_bin: None,
        manager_bin: None,
        nix_bin: PathBuf::from("nix"),
    };

    let legacy_client =
        DaemonClient::connect_or_spawn(temp.path.clone(), legacy_bin, test_toolchain()).await?;
    let legacy_pid = legacy_client
        .daemon_pid()
        .ok_or("expected running busy legacy daemon PID")?;

    let upgraded_client = Arc::new(
        DaemonClient::connect_or_spawn(temp.path.clone(), modern_bin, test_toolchain()).await?,
    );
    let backend = Arc::new(DaemonRolloutBackend::new(
        Arc::clone(&upgraded_client),
        "hash-v2",
    ));
    let coordinator = Arc::new(ComponentRolloutCoordinator::new(vec![
        backend as Arc<dyn ComponentRolloutBackend>,
    ]));

    let block = coordinator
        .ensure_daemon_ready_for_vm_launch(&upgraded_client, "hash-v2")
        .await;
    assert_eq!(
        block,
        Err(VmLaunchDaemonBlock::Deferred { active_sessions: 2 })
    );
    assert_eq!(upgraded_client.daemon_pid(), Some(legacy_pid));
    assert_eq!(
        coordinator.reports().first().map(|r| &r.status),
        Some(&ComponentRolloutState::Deferred {
            running_hash: String::from("legacy"),
            target_hash: String::from("hash-v2"),
            active_sessions: 2,
        })
    );

    if let Some(pid) = i32::try_from(legacy_pid).ok().and_then(Pid::from_raw) {
        assert!(
            test_kill_process(pid).is_ok(),
            "busy legacy daemon pid {legacy_pid} must stay alive"
        );
        kill_process(pid, Signal::TERM)?;
    }
    assert!(wait_for_pid_exit(legacy_pid, Duration::from_secs(5)).await);
    Ok(())
}

#[tokio::test]
async fn vm_launch_against_idle_legacy_daemon_replaces_on_demand_and_opens_vm()
-> Result<(), Box<dyn Error>> {
    let temp = TempDataDir::new("rollout-vm-ondemand")?;
    let legacy_bin = write_fake_daemon_wrapper_with_options(
        &temp.path,
        "fake-daemon-legacy-idle.sh",
        "legacy-ignored",
        0,
        true,
        0,
    )?;
    let modern_bin = write_fake_daemon_wrapper(&temp.path, "fake-daemon-modern.sh", "hash-v2", 0)?;

    let test_toolchain = || VmToolchainWire {
        agentic_vm_flake: Some(String::from("github:example/agentic-vm")),
        vm_flake_attr: Some(String::from("multi")),
        launcher_bin: None,
        attach_bin: None,
        manager_bin: None,
        nix_bin: PathBuf::from("nix"),
    };

    let legacy_client =
        DaemonClient::connect_or_spawn(temp.path.clone(), legacy_bin, test_toolchain()).await?;
    let legacy_pid = legacy_client
        .daemon_pid()
        .ok_or("expected running idle legacy daemon PID")?;

    let upgraded_client = Arc::new(
        DaemonClient::connect_or_spawn(temp.path.clone(), modern_bin, test_toolchain()).await?,
    );
    let backend = Arc::new(DaemonRolloutBackend::new(
        Arc::clone(&upgraded_client),
        "hash-v2",
    ));
    let coordinator = Arc::new(ComponentRolloutCoordinator::new(vec![
        backend as Arc<dyn ComponentRolloutBackend>,
    ]));

    coordinator
        .ensure_daemon_ready_for_vm_launch(&upgraded_client, "hash-v2")
        .await
        .map_err(|err| format!("expected on-demand legacy replacement to succeed: {err:?}"))?;

    let Some(size) = TerminalSize::new(120, 34) else {
        return Err("invalid test terminal size".into());
    };
    let opened = upgraded_client
        .open_tab(
            TabId::new("tab-fresh-vm"),
            LaunchSpec::LaunchVm {
                owner: TabOwner::Project(ProjectId::new("proj-vm")),
                workdir: String::from("/tmp/work"),
                git_repo_dir: None,
                entrypoint: None,
                label: String::from("Fresh VM"),
            },
            size,
            Vec::new(),
        )
        .await?;
    assert_eq!(opened.id.as_str(), "tab-fresh-vm");

    let new_pid = upgraded_client
        .daemon_pid()
        .ok_or("expected replacement daemon PID")?;
    assert_ne!(new_pid, legacy_pid);
    assert!(wait_for_pid_exit(legacy_pid, Duration::from_secs(5)).await);

    let stop_outcome = upgraded_client.stop_if_idle().await?;
    assert_eq!(
        stop_outcome,
        beamshift_daemon_protocol::client::DaemonStopOutcome::Stopped
    );
    assert!(wait_for_pid_exit(new_pid, Duration::from_secs(5)).await);
    Ok(())
}

#[tokio::test]
async fn unified_host_binary_spawns_internal_daemon_and_serves_ctl_subcommands()
-> Result<(), Box<dyn Error>> {
    let temp = TempDataDir::new("unified-host")?;
    let host_bin = PathBuf::from(env!("CARGO_BIN_EXE_beamshift"));

    let started = timeout(
        Duration::from_secs(30),
        Command::new(&host_bin)
            .args(["--bind", "127.0.0.1:0", "--nix-bin", "/bin/false"])
            .arg("--data-dir")
            .arg(&temp.path)
            .stdin(Stdio::null())
            .output(),
    )
    .await??;
    assert!(
        started.status.success(),
        "unified beamshift launch failed: stdout={} stderr={}",
        String::from_utf8_lossy(&started.stdout),
        String::from_utf8_lossy(&started.stderr)
    );

    let status_out = timeout(
        Duration::from_secs(15),
        Command::new(&host_bin)
            .args(["ctl", "--data-dir"])
            .arg(&temp.path)
            .args(["status", "--json"])
            .stdin(Stdio::null())
            .output(),
    )
    .await??;
    assert!(
        status_out.status.success(),
        "beamshift ctl status failed: stderr={}",
        String::from_utf8_lossy(&status_out.stderr)
    );
    let status: beamshift_server::control::ServerStatus =
        serde_json::from_slice(&status_out.stdout)?;
    assert!(status.running_daemon_hash.is_some());

    let ctl_symlink = temp.path.join("beamshift-ctl");
    std::os::unix::fs::symlink(&host_bin, &ctl_symlink)?;
    let stop_out = timeout(
        Duration::from_secs(15),
        Command::new(&ctl_symlink)
            .arg("--data-dir")
            .arg(&temp.path)
            .arg("stop")
            .stdin(Stdio::null())
            .output(),
    )
    .await??;
    assert!(
        stop_out.status.success(),
        "beamshift-ctl symlink stop failed: stderr={}",
        String::from_utf8_lossy(&stop_out.stderr)
    );
    assert!(wait_for_pid_exit(status.pid, Duration::from_secs(10)).await);

    let daemon_client = DaemonClient::connect_or_spawn(
        temp.path.clone(),
        PathBuf::from("/nonexistent-daemon"),
        VmToolchainWire {
            agentic_vm_flake: None,
            vm_flake_attr: None,
            launcher_bin: None,
            attach_bin: None,
            manager_bin: None,
            nix_bin: PathBuf::from("nix"),
        },
    )
    .await?;
    let daemon_pid = daemon_client.daemon_pid();
    let stop_daemon = daemon_client.stop_if_idle().await?;
    assert_eq!(
        stop_daemon,
        beamshift_daemon_protocol::client::DaemonStopOutcome::Stopped
    );
    if let Some(pid) = daemon_pid {
        assert!(wait_for_pid_exit(pid, Duration::from_secs(10)).await);
    }
    Ok(())
}
