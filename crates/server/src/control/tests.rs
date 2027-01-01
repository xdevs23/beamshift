// SPDX-License-Identifier: AGPL-3.0-only

use std::env;
use std::error::Error;
use std::fs::{self, Permissions};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener as StdTcpListener};
use std::os::fd::AsFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use beamshift_contracts::{ComponentKind, ComponentVersions};
use beamshift_core::access::{AccessStore, SEEDED_OWNER_ROLE_NAME};
use beamshift_store::SqliteStore;
use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
use tokio::net::{TcpListener, TcpStream, UnixListener, UnixStream};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    AuthorizeRequest, ChildToParent, ControlClient, ControlClientError, ControlErrorWire,
    ControlFrameError, ControlFrameReader, ControlFrameWriter, ControlListenerHandoff,
    ControlResponse, ControlRuntime, ControlRuntimeConfig, ControlServer, ControlSocketError,
    HandoffFdKind, HandoffFuture, HandoffHandler, HandoffHttpAction, HandoffRequest,
    HandoffTransferredFds, MAX_CONTROL_FRAME_BYTES, ParentToChild, ServerLock, ServerReady,
    ServerRunDirectory, ServerStatus, TlsMode, UnauthorizedPeerError, format_error_chain,
    format_handoff_skipped_summary, format_startup_summary, recv_fds, resolve_handoff_args_paths,
    sanitize_handoff_args, send_fds, validate_handoff_working_dir, verify_peer_uid,
};

struct TempDataDir {
    path: PathBuf,
}

impl TempDataDir {
    fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        let path = env::temp_dir().join(format!("beamshift-ctrl-{label}-{}", Uuid::new_v4()));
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

fn build_test_runtime(
    data_dir: &Path,
    run_dir: &ServerRunDirectory,
    store: Arc<SqliteStore>,
    shutdown: CancellationToken,
    on_stop_called: Arc<AtomicBool>,
) -> Arc<ControlRuntime> {
    let bind_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
    let bound_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 18_787);
    let vm_bridge_addr = Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 19_001));
    Arc::new(ControlRuntime::new(ControlRuntimeConfig {
        pid: process::id(),
        version: String::from("0.1.0-test"),
        web_assets_hash: String::from("0123456789abcdef"),
        components: ComponentVersions::new()
            .with_known(ComponentKind::WebAssets, "0123456789abcdef")
            .with_known(ComponentKind::Server, "server-test-hash")
            .with_known(ComponentKind::Daemon, "daemon-test-hash")
            .with_known(ComponentKind::Agentd, "agentd-test-hash"),
        executable_sha256: Some(String::from("exe-sha256-test-hash")),
        runtime_env_sha256: Some(String::from("env-sha256-test-hash")),
        running_daemon_hash: Some(Arc::new(|| Some(String::from("daemon-test-hash")))),
        component_rollouts: None,
        boot_id: String::from("boot-test-1"),
        started_at_ms: 1_700_000_000_000,
        bind_addr,
        bound_addr,
        vm_bridge_addr,
        tls_enabled: false,
        tailscale_socket: data_dir.join("missing-tailscaled.sock"),
        data_dir: data_dir.to_path_buf(),
        control_socket_path: run_dir.control_socket_path(),
        log_path: run_dir.log_path(),
        store,
        shutdown,
        on_stop: Some(Arc::new(move || {
            on_stop_called.store(true, Ordering::SeqCst);
        })),
        handoff_handler: None,
    }))
}

#[tokio::test]
async fn owner_only_permissions_and_peer_uid_authentication() -> Result<(), Box<dyn Error>> {
    let temp = TempDataDir::new("perms")?;
    let run_dir = ServerRunDirectory::new(&temp.path);
    fs::create_dir_all(run_dir.path())?;
    fs::set_permissions(run_dir.path(), Permissions::from_mode(0o755))?;

    let lock = ServerLock::acquire(&run_dir)?;
    let log_file = run_dir.open_log()?;
    drop(log_file);
    let socket = lock.bind_control_socket()?;

    assert_eq!(
        fs::metadata(run_dir.path())?.permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(run_dir.lock_path())?.permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(run_dir.log_path())?.permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(socket.path())?.permissions().mode() & 0o777,
        0o600
    );

    let expected_uid = socket.expected_uid();
    assert!(verify_peer_uid(expected_uid, expected_uid).is_ok());
    assert_eq!(
        verify_peer_uid(expected_uid.wrapping_add(1), expected_uid),
        Err(UnauthorizedPeerError {
            peer_uid: expected_uid.wrapping_add(1),
            expected_uid,
        })
    );

    let socket_path = socket.path().to_path_buf();
    let (client_res, accept_res) = tokio::join!(
        UnixStream::connect(&socket_path),
        socket.accept_authenticated()
    );
    let client_stream = client_res?;
    let accepted_stream = accept_res?;
    assert_eq!(accepted_stream.peer_cred()?.uid(), expected_uid);
    drop((client_stream, accepted_stream));

    drop(socket);
    assert!(!socket_path.exists());
    drop(lock);
    Ok(())
}

#[tokio::test]
async fn dropping_replaced_socket_does_not_unlink_newer_socket() -> Result<(), Box<dyn Error>> {
    let temp = TempDataDir::new("inode-guard")?;
    let run_dir = ServerRunDirectory::new(&temp.path);
    let lock = ServerLock::acquire(&run_dir)?;
    let old_socket = lock.bind_control_socket()?;
    let socket_path = old_socket.path().to_path_buf();

    fs::remove_file(&socket_path)?;
    let replacement = UnixListener::bind(&socket_path)?;

    drop(old_socket);
    assert!(socket_path.exists());

    drop(replacement);
    fs::remove_file(&socket_path)?;
    drop(lock);
    Ok(())
}

#[tokio::test]
async fn server_lock_detects_contention_and_releases_cleanly() -> Result<(), Box<dyn Error>> {
    let temp = TempDataDir::new("lock")?;
    let run_dir = ServerRunDirectory::new(&temp.path);

    let first = ServerLock::acquire(&run_dir)?;
    let contended = ServerLock::acquire(&run_dir);
    assert!(matches!(
        contended,
        Err(ControlSocketError::AlreadyRunning { .. })
    ));

    drop(first);

    let reacquired = ServerLock::acquire(&run_dir)?;
    drop(reacquired);
    Ok(())
}

#[tokio::test]
async fn bind_refuses_non_socket_file_at_control_socket_path() -> Result<(), Box<dyn Error>> {
    let temp = TempDataDir::new("not-socket")?;
    let run_dir = ServerRunDirectory::new(&temp.path);
    let lock = ServerLock::acquire(&run_dir)?;
    fs::write(run_dir.control_socket_path(), b"regular-file")?;

    let err = lock.bind_control_socket();
    assert!(matches!(
        err,
        Err(ControlSocketError::StaleSocketNotASocket { .. })
    ));
    drop(lock);
    Ok(())
}

#[tokio::test]
async fn control_status_and_stop_round_trip() -> Result<(), Box<dyn Error>> {
    let temp = TempDataDir::new("status-stop")?;
    let run_dir = ServerRunDirectory::new(&temp.path);
    let lock = ServerLock::acquire(&run_dir)?;
    let socket = lock.bind_control_socket()?;
    let store = Arc::new(SqliteStore::open(&temp.path)?);
    let shutdown = CancellationToken::new();
    let on_stop_called = Arc::new(AtomicBool::new(false));
    let runtime = build_test_runtime(
        &temp.path,
        &run_dir,
        store,
        shutdown.clone(),
        Arc::clone(&on_stop_called),
    );
    let (handoff_tx, handoff_rx) = ControlListenerHandoff::pair();
    let server_task = ControlServer::spawn_with_handoff(socket, runtime, handoff_rx);
    let client = ControlClient::for_data_dir(&temp.path);

    let status = client.status().await?;
    assert_eq!(status.pid, process::id());
    assert_eq!(status.version, "0.1.0-test");
    assert_eq!(status.web_assets_hash, "0123456789abcdef");
    assert_eq!(
        status.components.get_known(ComponentKind::WebAssets),
        Some("0123456789abcdef")
    );
    assert_eq!(
        status.components.get_known(ComponentKind::Server),
        Some("server-test-hash")
    );
    assert_eq!(
        status.components.get_known(ComponentKind::Daemon),
        Some("daemon-test-hash")
    );
    assert_eq!(
        status.components.get_known(ComponentKind::Agentd),
        Some("agentd-test-hash")
    );
    assert_eq!(
        status.running_daemon_hash.as_deref(),
        Some("daemon-test-hash")
    );
    assert_eq!(
        status.executable_sha256.as_deref(),
        Some("exe-sha256-test-hash")
    );
    assert_eq!(
        status.runtime_env_sha256.as_deref(),
        Some("env-sha256-test-hash")
    );
    assert_eq!(status.boot_id, "boot-test-1");
    assert_eq!(status.started_at_ms, 1_700_000_000_000);
    assert_eq!(
        status.bound_addr,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 18_787)
    );
    assert_eq!(
        status.vm_bridge_addr,
        Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 19_001))
    );
    assert_eq!(status.tls_mode, TlsMode::Disabled);
    assert_eq!(
        status.discovered_urls,
        vec![String::from("http://127.0.0.1:18787")]
    );
    assert_eq!(status.data_dir, temp.path);
    assert_eq!(status.control_socket_path, run_dir.control_socket_path());
    assert_eq!(status.log_path, run_dir.log_path());

    client.stop().await?;
    assert!(on_stop_called.load(Ordering::SeqCst));
    assert!(shutdown.is_cancelled());

    server_task.await?;
    assert!(!run_dir.control_socket_path().exists());

    let after_stop = client.status().await;
    assert!(matches!(after_stop, Err(ref err) if err.is_server_absent()));

    drop(handoff_tx);
    drop(lock);
    Ok(())
}

#[tokio::test]
async fn control_authorize_mints_through_server_store_and_validates_inputs()
-> Result<(), Box<dyn Error>> {
    let temp = TempDataDir::new("authorize")?;
    let run_dir = ServerRunDirectory::new(&temp.path);
    let lock = ServerLock::acquire(&run_dir)?;
    let socket = lock.bind_control_socket()?;
    let store = Arc::new(SqliteStore::open(&temp.path)?);
    let shutdown = CancellationToken::new();
    let runtime = build_test_runtime(
        &temp.path,
        &run_dir,
        Arc::clone(&store),
        shutdown,
        Arc::new(AtomicBool::new(false)),
    );
    let (handoff_tx, handoff_rx) = ControlListenerHandoff::pair();
    let server_task = ControlServer::spawn_with_handoff(socket, runtime, handoff_rx);
    let client = ControlClient::for_data_dir(&temp.path);

    let authorized = client
        .authorize(AuthorizeRequest {
            role: String::from(SEEDED_OWNER_ROLE_NAME),
            label: Some(String::from("Phone")),
            ttl_mins: Some(15),
            permanent: false,
            url_override: None,
        })
        .await?;
    assert_eq!(authorized.role_name, SEEDED_OWNER_ROLE_NAME);
    assert_eq!(authorized.label.as_deref(), Some("Phone"));
    assert!(authorized.single_use);
    assert_eq!(authorized.ttl_mins, Some(15));
    assert!(authorized.expires_at.is_some());
    assert!(!authorized.token.is_empty());
    assert_eq!(
        authorized.base_urls,
        vec![String::from("http://127.0.0.1:18787")]
    );
    assert_eq!(
        authorized.redeem_urls,
        vec![format!(
            "http://127.0.0.1:18787/auth/redeem?token={}",
            authorized.token
        )]
    );
    assert!(!format!("{authorized:?}").contains(&authorized.token));

    let persisted_links = store.list_access_links()?;
    assert!(
        persisted_links
            .iter()
            .any(|link| link.id.as_i64() == authorized.link_id)
    );

    let permanent = client
        .authorize(AuthorizeRequest {
            role: String::from(SEEDED_OWNER_ROLE_NAME),
            label: None,
            ttl_mins: None,
            permanent: true,
            url_override: Some(String::from("https://beam.example/")),
        })
        .await?;
    assert!(!permanent.single_use);
    assert_eq!(permanent.expires_at, None);
    assert_eq!(permanent.ttl_mins, None);
    assert_eq!(
        permanent.base_urls,
        vec![String::from("https://beam.example")]
    );
    assert_eq!(
        permanent.redeem_urls,
        vec![format!(
            "https://beam.example/auth/redeem?token={}",
            permanent.token
        )]
    );

    client.stop().await?;
    server_task.await?;
    drop(handoff_tx);
    drop(lock);
    Ok(())
}

#[tokio::test]
async fn control_authorize_rejects_invalid_requests() -> Result<(), Box<dyn Error>> {
    let temp = TempDataDir::new("authorize-errors")?;
    let run_dir = ServerRunDirectory::new(&temp.path);
    let lock = ServerLock::acquire(&run_dir)?;
    let socket = lock.bind_control_socket()?;
    let store = Arc::new(SqliteStore::open(&temp.path)?);
    let shutdown = CancellationToken::new();
    let runtime = build_test_runtime(
        &temp.path,
        &run_dir,
        store,
        shutdown,
        Arc::new(AtomicBool::new(false)),
    );
    let (handoff_tx, handoff_rx) = ControlListenerHandoff::pair();
    let server_task = ControlServer::spawn_with_handoff(socket, runtime, handoff_rx);
    let client = ControlClient::for_data_dir(&temp.path);

    let conflict = client
        .authorize(AuthorizeRequest {
            role: String::from(SEEDED_OWNER_ROLE_NAME),
            label: None,
            ttl_mins: Some(5),
            permanent: true,
            url_override: None,
        })
        .await;
    assert!(matches!(
        conflict,
        Err(ControlClientError::Server(
            ControlErrorWire::ConflictingLifetime
        ))
    ));

    let bad_ttl = client
        .authorize(AuthorizeRequest {
            role: String::from(SEEDED_OWNER_ROLE_NAME),
            label: None,
            ttl_mins: Some(0),
            permanent: false,
            url_override: None,
        })
        .await;
    assert!(matches!(
        bad_ttl,
        Err(ControlClientError::Server(
            ControlErrorWire::InvalidTtlMinutes { ttl_mins: 0 }
        ))
    ));

    let missing_role = client
        .authorize(AuthorizeRequest {
            role: String::from("nonexistent-role"),
            label: None,
            ttl_mins: None,
            permanent: false,
            url_override: None,
        })
        .await;
    assert!(matches!(
        missing_role,
        Err(ControlClientError::Server(
            ControlErrorWire::RoleNotFound { .. }
        ))
    ));

    client.stop().await?;
    server_task.await?;
    drop(handoff_tx);
    drop(lock);
    Ok(())
}

#[tokio::test]
async fn control_handoff_validates_path_and_returns_not_implemented() -> Result<(), Box<dyn Error>>
{
    let temp = TempDataDir::new("handoff")?;
    let run_dir = ServerRunDirectory::new(&temp.path);
    let lock = ServerLock::acquire(&run_dir)?;
    let socket = lock.bind_control_socket()?;
    let store = Arc::new(SqliteStore::open(&temp.path)?);
    let shutdown = CancellationToken::new();
    let runtime = build_test_runtime(
        &temp.path,
        &run_dir,
        store,
        shutdown,
        Arc::new(AtomicBool::new(false)),
    );
    let (handoff_tx, handoff_rx) = ControlListenerHandoff::pair();
    let server_task = ControlServer::spawn_with_handoff(socket, runtime, handoff_rx);
    let client = ControlClient::for_data_dir(&temp.path);

    let invalid_handoff = client
        .handoff(HandoffRequest {
            binary_path: PathBuf::from("relative/beamshift-server"),
            args: Vec::new(),
            working_dir: temp.path.clone(),
            env: Vec::new(),
        })
        .await;
    assert!(matches!(
        invalid_handoff,
        Err(ControlClientError::Server(
            ControlErrorWire::InvalidBinaryPath { .. }
        ))
    ));

    let non_exec_path = temp.path.join("not-executable");
    fs::write(&non_exec_path, b"plain file")?;
    fs::set_permissions(&non_exec_path, Permissions::from_mode(0o600))?;
    let non_exec_handoff = client
        .handoff(HandoffRequest {
            binary_path: non_exec_path,
            args: Vec::new(),
            working_dir: temp.path.clone(),
            env: Vec::new(),
        })
        .await;
    assert!(matches!(
        non_exec_handoff,
        Err(ControlClientError::Server(
            ControlErrorWire::InvalidBinaryPath { .. }
        ))
    ));

    let relative_cwd_handoff = client
        .handoff(HandoffRequest {
            binary_path: env::current_exe()?,
            args: Vec::new(),
            working_dir: PathBuf::from("relative/cwd"),
            env: Vec::new(),
        })
        .await;
    assert!(matches!(
        relative_cwd_handoff,
        Err(ControlClientError::Server(
            ControlErrorWire::InvalidRequest { .. }
        ))
    ));

    let unsupported_handoff = client
        .handoff(HandoffRequest {
            binary_path: env::current_exe()?,
            args: vec![String::from("--tls")],
            working_dir: temp.path.clone(),
            env: Vec::new(),
        })
        .await;
    assert!(matches!(
        unsupported_handoff,
        Err(ControlClientError::Server(ControlErrorWire::NotImplemented { ref operation }))
            if operation == "handoff"
    ));

    client.stop().await?;
    server_task.await?;
    drop(handoff_tx);
    drop(lock);
    Ok(())
}

struct BlockingHandoffHandler {
    entered: Arc<Notify>,
    release: Arc<Notify>,
    should_succeed: Arc<AtomicBool>,
}

impl HandoffHandler for BlockingHandoffHandler {
    fn handle_handoff(&self, _request: HandoffRequest) -> HandoffFuture<'_> {
        let entered = Arc::clone(&self.entered);
        let release = Arc::clone(&self.release);
        let should_succeed = Arc::clone(&self.should_succeed);
        Box::pin(async move {
            entered.notify_one();
            release.notified().await;
            if should_succeed.load(Ordering::SeqCst) {
                Ok(42_424)
            } else {
                Err(ControlErrorWire::HandoffFailed {
                    message: String::from("simulated sealed boot failure"),
                })
            }
        })
    }
}

fn empty_handoff_request(binary_path: PathBuf, working_dir: PathBuf) -> HandoffRequest {
    HandoffRequest {
        binary_path,
        args: Vec::new(),
        working_dir,
        env: Vec::new(),
    }
}

#[tokio::test]
async fn control_handoff_rejects_concurrent_and_shutting_down_requests()
-> Result<(), Box<dyn Error>> {
    let temp = TempDataDir::new("conc")?;
    let run_dir = ServerRunDirectory::new(&temp.path);
    let lock = ServerLock::acquire(&run_dir)?;
    let socket = lock.bind_control_socket()?;
    let store = Arc::new(SqliteStore::open(&temp.path)?);
    let shutdown = CancellationToken::new();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let should_succeed = Arc::new(AtomicBool::new(false));
    let handler: Arc<dyn HandoffHandler> = Arc::new(BlockingHandoffHandler {
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
        should_succeed: Arc::clone(&should_succeed),
    });
    let runtime = Arc::new(ControlRuntime::new(ControlRuntimeConfig {
        pid: process::id(),
        version: String::from("0.1.0-test"),
        web_assets_hash: String::from("0123456789abcdef"),
        components: ComponentVersions::new(),
        executable_sha256: None,
        runtime_env_sha256: None,
        running_daemon_hash: None,
        component_rollouts: None,
        boot_id: String::from("boot-conc-1"),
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
    let client = ControlClient::for_data_dir(&temp.path);
    let exe = env::current_exe()?;

    let client_first = client.clone();
    let req_first = empty_handoff_request(exe.clone(), temp.path.clone());
    let first_task = tokio::spawn(async move { client_first.handoff(req_first).await });
    entered.notified().await;

    let concurrent = client
        .handoff(empty_handoff_request(exe.clone(), temp.path.clone()))
        .await;
    assert!(matches!(
        concurrent,
        Err(ControlClientError::Server(
            ControlErrorWire::HandoffInProgress
        ))
    ));

    release.notify_one();
    let first_outcome = first_task.await?;
    assert!(matches!(
        first_outcome,
        Err(ControlClientError::Server(
            ControlErrorWire::HandoffFailed { .. }
        ))
    ));

    should_succeed.store(true, Ordering::SeqCst);
    let client_second = client.clone();
    let req_second = empty_handoff_request(exe, temp.path.clone());
    let second_task = tokio::spawn(async move { client_second.handoff(req_second).await });
    entered.notified().await;
    release.notify_one();
    let new_pid = second_task.await??;
    assert_eq!(new_pid, 42_424);
    assert!(shutdown.is_cancelled());

    server_task.await?;
    drop(handoff_tx);
    drop(lock);
    Ok(())
}

#[tokio::test]
async fn scm_rights_transfers_tcp_listener_and_server_lock_without_refusal()
-> Result<(), Box<dyn Error>> {
    let temp = TempDataDir::new("scm-rights")?;
    let run_dir = ServerRunDirectory::new(&temp.path);
    let lock = ServerLock::acquire(&run_dir)?;
    let listener = StdTcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))?;
    let bound_addr = listener.local_addr()?;

    let (sender_stream, receiver_stream) = UnixStream::pair()?;
    let lock_file = lock
        .into_file_for_handoff()
        .ok_or("server lock file unexpectedly missing")?;
    let kinds = vec![HandoffFdKind::HttpListener, HandoffFdKind::ServerLock];

    let send_fut = async {
        let borrowed = [listener.as_fd(), lock_file.as_fd()];
        send_fds(&sender_stream, &borrowed).await
    };
    let recv_fut = recv_fds(&receiver_stream, kinds.len());
    let (send_res, recv_res) = tokio::join!(send_fut, recv_fut);
    send_res?;
    let received_fds = recv_res?;
    let transferred = HandoffTransferredFds::from_kinds_and_fds(&kinds, None, received_fds)?;

    drop(listener);
    drop(lock_file);

    assert!(matches!(
        ServerLock::acquire(&run_dir),
        Err(ControlSocketError::AlreadyRunning { .. })
    ));

    let inherited_tcp = transferred
        .http_listener
        .ok_or("missing transferred TCP listener")?;
    inherited_tcp.set_nonblocking(true)?;
    let tokio_listener = TcpListener::from_std(inherited_tcp)?;

    let client_connect = TcpStream::connect(bound_addr);
    let server_accept = tokio_listener.accept();
    let (client_res, accept_res) = tokio::join!(client_connect, server_accept);
    let mut client_stream = client_res?;
    let (mut server_stream, _) = accept_res?;

    client_stream.write_all(b"ping").await?;
    let mut buf = [0_u8; 4];
    let bytes_read = server_stream.read_exact(&mut buf).await?;
    assert_eq!(bytes_read, buf.len());
    assert_eq!(&buf, b"ping");

    drop((client_stream, server_stream, tokio_listener));
    let inherited_lock_file = transferred
        .server_lock
        .ok_or("missing transferred server lock file")?;
    let inherited_lock = ServerLock::from_inherited(inherited_lock_file, run_dir.clone())?;
    assert!(matches!(
        ServerLock::acquire(&run_dir),
        Err(ControlSocketError::AlreadyRunning { .. })
    ));
    drop(inherited_lock);

    let wrong_file = fs::File::create(temp.path.join("unrelated.lock"))?;
    assert!(matches!(
        ServerLock::from_inherited(wrong_file, run_dir.clone()),
        Err(ControlSocketError::LockIdentityMismatch { .. })
    ));

    let reacquired = ServerLock::acquire(&run_dir)?;
    drop(reacquired);
    Ok(())
}

#[tokio::test]
async fn scm_rights_transfers_http_udp_socket_beside_listed_kinds() -> Result<(), Box<dyn Error>> {
    let loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
    let bundle = HandoffTransferredFds {
        http_listener: Some(StdTcpListener::bind(loopback)?),
        http_udp_socket: Some(std::net::UdpSocket::bind(loopback)?),
        ..HandoffTransferredFds::default()
    };
    let tcp_fd = bundle.http_listener.as_ref().ok_or("missing listener")?;
    let udp_fd = bundle.http_udp_socket.as_ref().ok_or("missing socket")?;
    let tcp_address = tcp_fd.local_addr()?;
    let udp_address = udp_fd.local_addr()?;
    let kinds = bundle.fd_kinds();
    let udp_index = bundle.http_udp_fd_index();

    let (parent, child) = UnixStream::pair()?;
    let borrowed = [tcp_fd.as_fd(), udp_fd.as_fd()];
    let (sent, received) = tokio::join!(
        send_fds(&parent, &borrowed),
        recv_fds(&child, borrowed.len())
    );
    sent?;
    let received = HandoffTransferredFds::from_kinds_and_fds(&kinds, udp_index, received?)?;

    let received_tcp = received.http_listener.ok_or("missing received listener")?;
    let received_udp = received.http_udp_socket.ok_or("missing received socket")?;
    assert_eq!(received_tcp.local_addr()?, tcp_address);
    assert_eq!(received_udp.local_addr()?, udp_address);
    assert!(HandoffTransferredFds::from_kinds_and_fds(&[], Some(0), Vec::new()).is_err());
    Ok(())
}

#[test]
fn handoff_messages_from_servers_without_http3_still_parse() -> Result<(), Box<dyn Error>> {
    let ready: ChildToParent = serde_json::from_value(serde_json::json!({
        "type": "sealed_ready",
        "pid": 7,
        "http_action": "reuse_inherited",
    }))?;
    assert_eq!(
        ready,
        ChildToParent::SealedReady {
            pid: 7,
            http_action: HandoffHttpAction::ReuseInherited,
            accepts_http_udp: false,
        }
    );
    let transfer: ParentToChild = serde_json::from_value(serde_json::json!({
        "type": "transfer",
        "old_pid": 7,
        "bind_addr": "127.0.0.1:0",
        "bound_addr": "127.0.0.1:8787",
        "vm_bridge_addr": null,
        "tls_enabled": true,
        "fd_kinds": ["http_listener"],
    }))?;
    let ParentToChild::Transfer(metadata) = transfer else {
        return Err("expected transfer metadata".into());
    };
    assert_eq!(metadata.http_udp_fd_index, None);
    Ok(())
}

#[test]
fn sanitize_handoff_args_strips_internal_flags_and_preserves_config() -> Result<(), Box<dyn Error>>
{
    let raw = [
        "--foreground",
        "--bind",
        "127.0.0.1:9123",
        "--daemon-child",
        "--handoff-socket",
        "/tmp/old.sock",
        "--handoff-socket=/tmp/other.sock",
        "--tls",
        "--data-dir",
        "/tmp/beamshift-data",
    ];
    let sanitized = sanitize_handoff_args(&raw)?;
    assert_eq!(
        sanitized,
        vec![
            "--bind",
            "127.0.0.1:9123",
            "--tls",
            "--data-dir",
            "/tmp/beamshift-data",
        ]
    );
    Ok(())
}

#[tokio::test]
async fn server_rejects_oversized_frames_and_malformed_json_without_crashing()
-> Result<(), Box<dyn Error>> {
    let temp = TempDataDir::new("framing")?;
    let run_dir = ServerRunDirectory::new(&temp.path);
    let lock = ServerLock::acquire(&run_dir)?;
    let socket = lock.bind_control_socket()?;
    let store = Arc::new(SqliteStore::open(&temp.path)?);
    let shutdown = CancellationToken::new();
    let runtime = build_test_runtime(
        &temp.path,
        &run_dir,
        store,
        shutdown.clone(),
        Arc::new(AtomicBool::new(false)),
    );
    let (handoff_tx, handoff_rx) = ControlListenerHandoff::pair();
    let server_task = ControlServer::spawn_with_handoff(socket, runtime, handoff_rx);

    let mut oversized_stream = UnixStream::connect(run_dir.control_socket_path()).await?;
    let too_big_len = u32::try_from(MAX_CONTROL_FRAME_BYTES + 1)?;
    oversized_stream
        .write_all(&too_big_len.to_be_bytes())
        .await?;
    oversized_stream.flush().await?;
    let oversized_reply = ControlFrameReader::new(&mut oversized_stream)
        .read::<ControlResponse>()
        .await?;
    assert!(matches!(
        oversized_reply,
        Some(ControlResponse::Error(
            ControlErrorWire::InvalidRequest { .. }
        ))
    ));
    drop(oversized_stream);

    let mut malformed_stream = UnixStream::connect(run_dir.control_socket_path()).await?;
    let bad_json = b"{not-valid-json";
    let bad_len = u32::try_from(bad_json.len())?;
    malformed_stream.write_all(&bad_len.to_be_bytes()).await?;
    malformed_stream.write_all(bad_json).await?;
    malformed_stream.flush().await?;
    let malformed_reply = ControlFrameReader::new(&mut malformed_stream)
        .read::<ControlResponse>()
        .await?;
    assert!(matches!(
        malformed_reply,
        Some(ControlResponse::Error(
            ControlErrorWire::InvalidRequest { .. }
        ))
    ));
    drop(malformed_stream);

    let client = ControlClient::for_data_dir(&temp.path);
    let status = client.status().await?;
    assert_eq!(status.boot_id, "boot-test-1");

    client.stop().await?;
    server_task.await?;
    drop(handoff_tx);
    drop(lock);
    Ok(())
}

#[tokio::test]
async fn frame_codec_enforces_size_cap_and_truncation() -> Result<(), Box<dyn Error>> {
    let (mut writer_end, reader_end) = duplex(1024);
    let oversized_payload = "a".repeat(MAX_CONTROL_FRAME_BYTES + 1);
    let write_err = ControlFrameWriter::new(&mut writer_end)
        .write(&oversized_payload)
        .await;
    assert!(matches!(write_err, Err(ControlFrameError::TooLarge { .. })));

    writer_end.write_all(&[0, 0, 0, 10, b'{', b'"']).await?;
    drop(writer_end);
    let read_err = ControlFrameReader::new(reader_end)
        .read::<ControlResponse>()
        .await;
    assert!(matches!(
        read_err,
        Err(ControlFrameError::Truncated { buffered_bytes: 6 })
    ));
    Ok(())
}

#[test]
fn startup_summary_formats_single_and_multiple_urls() -> Result<(), Box<dyn Error>> {
    let single = ServerReady {
        pid: 4242,
        version: String::from("0.1.0"),
        boot_id: String::from("boot-1"),
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8787),
        bound_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8787),
        vm_bridge_addr: None,
        tls_mode: TlsMode::Disabled,
        discovered_urls: vec![String::from("http://127.0.0.1:8787")],
        data_dir: PathBuf::from("/tmp/beamshift"),
        control_socket_path: PathBuf::from("/tmp/beamshift/run/control.sock"),
        log_path: PathBuf::from("/tmp/beamshift/run/server.log"),
    };
    let encoded = serde_json::to_string(&single)?;
    let decoded: ServerReady = serde_json::from_str(&encoded)?;
    assert_eq!(decoded, single);

    let single_summary = format_startup_summary(&single);
    assert!(single_summary.contains("pid 4242"));
    assert!(single_summary.contains("URL: http://127.0.0.1:8787"));
    assert!(single_summary.contains("Control socket: /tmp/beamshift/run/control.sock"));
    assert!(single_summary.contains("Log file: /tmp/beamshift/run/server.log"));
    assert!(!single_summary.contains("TLS:"));

    let mut multi = single;
    multi.tls_mode = TlsMode::Tailscale;
    multi.discovered_urls = vec![
        String::from("https://box.tailnet.ts.net:8787"),
        String::from("https://127.0.0.1:8787"),
    ];
    let multi_summary = format_startup_summary(&multi);
    assert!(multi_summary.contains("URLs:"));
    assert!(multi_summary.contains("https://box.tailnet.ts.net:8787"));
    assert!(multi_summary.contains("https://127.0.0.1:8787"));
    assert!(multi_summary.contains("TLS: tailscale"));
    Ok(())
}

#[test]
fn resolve_handoff_args_paths_and_working_dir_validation() -> Result<(), Box<dyn Error>> {
    let temp = TempDataDir::new("paths")?;
    assert!(validate_handoff_working_dir(&temp.path).is_ok());
    assert!(validate_handoff_working_dir(Path::new("")).is_err());
    assert!(validate_handoff_working_dir(Path::new("relative/dir")).is_err());
    let regular_file = temp.path.join("file.txt");
    fs::write(&regular_file, b"hi")?;
    assert!(validate_handoff_working_dir(&regular_file).is_err());

    let args = vec![
        String::from("--data-dir"),
        String::from("./data"),
        String::from("--daemon-bin=bin/beamshift-daemon"),
        String::from("--fonts-dir"),
        String::from("/abs/fonts"),
        String::from("--bind"),
        String::from("127.0.0.1:8787"),
    ];
    let resolved = resolve_handoff_args_paths(&args, &temp.path);
    assert_eq!(
        resolved,
        vec![
            String::from("--data-dir"),
            temp.path.join("./data").to_string_lossy().into_owned(),
            format!(
                "--daemon-bin={}",
                temp.path.join("bin/beamshift-daemon").display()
            ),
            String::from("--fonts-dir"),
            String::from("/abs/fonts"),
            String::from("--bind"),
            String::from("127.0.0.1:8787"),
        ]
    );

    let nested = ControlSocketError::Bind {
        path: temp.path.join("sock"),
        source: std::io::Error::new(std::io::ErrorKind::AddrInUse, "address already in use"),
    };
    let chain = format_error_chain(&nested);
    assert!(chain.contains("failed to bind control socket"));
    assert!(chain.contains("address already in use"));
    Ok(())
}

#[test]
fn server_status_wire_compat_defaults_missing_executable_sha256_and_formats_skip_summary()
-> Result<(), Box<dyn Error>> {
    let legacy: ServerStatus = serde_json::from_value(serde_json::json!({
        "pid": 4242,
        "version": "0.1.0",
        "web_assets_hash": "0123456789abcdef",
        "boot_id": "boot-legacy",
        "started_at_ms": 1_700_000_000_000_i64,
        "bind_addr": "127.0.0.1:8787",
        "bound_addr": "127.0.0.1:8787",
        "vm_bridge_addr": null,
        "tls_mode": "disabled",
        "discovered_urls": ["http://127.0.0.1:8787"],
        "data_dir": "/tmp/beamshift",
        "control_socket_path": "/tmp/beamshift/run/control.sock",
        "log_path": "/tmp/beamshift/run/server.log",
    }))?;
    assert_eq!(legacy.executable_sha256, None);
    assert_eq!(legacy.runtime_env_sha256, None);
    let encoded_legacy = serde_json::to_value(&legacy)?;
    assert!(encoded_legacy.get("executable_sha256").is_none());
    assert!(encoded_legacy.get("runtime_env_sha256").is_none());

    let summary = format_handoff_skipped_summary(&legacy);
    assert!(
        summary.contains("beamshift-server is already running the same version 0.1.0 (01234567)")
    );
    assert!(summary.contains("pid 4242"));
    assert!(summary.contains("skipping handoff"));
    assert!(summary.contains("URL: http://127.0.0.1:8787"));
    assert!(summary.contains("Control socket: /tmp/beamshift/run/control.sock"));
    assert!(summary.contains("Log file: /tmp/beamshift/run/server.log"));
    assert!(!summary.contains('\u{2014}'));
    assert!(!summary.contains(';'));

    let mut deferred_status = legacy;
    deferred_status.components = ComponentVersions::new()
        .with_known(ComponentKind::Server, "a1b2c3d4e5f67890")
        .with_known(ComponentKind::Daemon, "dmn-new-99990000");
    deferred_status.running_daemon_hash = Some(String::from("dmn-old-11112222"));
    deferred_status.component_rollouts = vec![super::ComponentRolloutReport {
        component: String::from("daemon"),
        target_hash: Some(String::from("dmn-new-99990000")),
        running_hash: Some(String::from("dmn-old-11112222")),
        status: super::ComponentRolloutState::Deferred {
            running_hash: String::from("dmn-old-11112222"),
            target_hash: String::from("dmn-new-99990000"),
            active_sessions: 2,
        },
    }];
    let deferred_summary = format_handoff_skipped_summary(&deferred_status);
    assert!(deferred_summary.contains("same version 0.1.0 (a1b2c3d4)"));
    assert!(deferred_summary.contains("Warning: daemon rollout deferred (2 active sessions"));
    assert!(deferred_summary.contains("dmn-old-"));
    assert!(deferred_summary.contains("dmn-new-"));
    assert!(!deferred_summary.contains('\u{2014}'));
    assert!(!deferred_summary.contains(';'));
    Ok(())
}
