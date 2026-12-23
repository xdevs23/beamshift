// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

use std::env;
use std::error::Error;
use std::fs::{self, Permissions};
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use beamshift_contracts::HealthStatus;
use beamshift_daemon_protocol::frame::{FrameReader, FrameWriter};
use beamshift_daemon_protocol::protocol::{
    ClientHello, DaemonCapabilities, LEGACY_WIRE_COMPAT_VERSION, RpcRequest, RpcResponse,
    ServerEvent,
};
use beamshift_daemon_protocol::run_dir::RunDirectory;
use beamshift_server::control::{
    ControlClient, ControlClientError, ControlErrorWire, HandoffRequest,
};
use rustix::process::{Pid, test_kill_process};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UnixListener, UnixStream};
use tokio::process::Command;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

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

#[tokio::test]
async fn end_to_end_self_handoff_preserves_listener_and_recovers_from_failed_child()
-> Result<(), Box<dyn Error>> {
    let temp = TempDataDir::new("e2e")?;
    let fake_daemon = FakeDaemon::start(&temp.path)?;
    let server_bin = PathBuf::from(env!("CARGO_BIN_EXE_beamshift-server"));

    let start_output = timeout(
        Duration::from_secs(30),
        Command::new(&server_bin)
            .arg("--bind")
            .arg("127.0.0.1:0")
            .arg("--data-dir")
            .arg(&temp.path)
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

    let client = ControlClient::for_data_dir(&temp.path);
    let status_before = client.status().await?;
    let bound_addr = status_before.bound_addr;
    let health_before = fetch_health(bound_addr)
        .await
        .map_err(|err| format!("initial /health failed: {err}"))?;
    assert_eq!(
        health_before.boot_id.as_deref(),
        Some(status_before.boot_id.as_str())
    );

    verify_failed_handoff_preserves_old_server(&temp.path, &client, &status_before).await?;

    let probe = HealthProbeHandle::start(bound_addr);
    let handoff_output = timeout(
        Duration::from_secs(45),
        Command::new(&server_bin)
            .arg("--foreground")
            .arg("--data-dir")
            .arg(&temp.path)
            .stdin(Stdio::null())
            .output(),
    )
    .await??;
    let (probe_ok, probe_err) = probe.finish().await?;

    let handoff_stdout = String::from_utf8_lossy(&handoff_output.stdout);
    let handoff_stderr = String::from_utf8_lossy(&handoff_output.stderr);
    assert!(
        handoff_output.status.success(),
        "self-handoff launch failed: stdout={handoff_stdout} stderr={handoff_stderr}"
    );
    assert!(
        handoff_stdout.contains("handed off cleanly"),
        "unexpected handoff summary: {handoff_stdout}"
    );
    assert!(
        probe_ok > 0,
        "expected continuous /health probes to run during handoff"
    );
    assert_eq!(probe_err, 0, "zero connections should drop during handoff");

    let status_after = client.status().await?;
    assert_ne!(status_after.pid, status_before.pid);
    assert_ne!(status_after.boot_id, status_before.boot_id);
    assert_eq!(status_after.bound_addr, bound_addr);
    assert!(handoff_stdout.contains(&format!("new pid {}", status_after.pid)));

    let health_after = fetch_health(bound_addr)
        .await
        .map_err(|err| format!("post-handoff /health failed: {err}"))?;
    assert_eq!(
        health_after.boot_id.as_deref(),
        Some(status_after.boot_id.as_str())
    );
    assert!(
        wait_for_pid_exit(status_before.pid, Duration::from_secs(10)).await,
        "old server pid {} did not exit after handoff",
        status_before.pid
    );
    assert!(
        fake_daemon.attach_count() >= 2,
        "expected both old and replacement servers to attach to daemon"
    );

    client.stop().await?;
    assert!(
        wait_for_pid_exit(status_after.pid, Duration::from_secs(10)).await,
        "replacement server pid {} did not exit after stop",
        status_after.pid
    );
    fake_daemon.stop().await;
    Ok(())
}
