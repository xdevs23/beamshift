// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

use std::any::Any;
use std::collections::VecDeque;
use std::env;
use std::error::Error;
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use beamshift_guest_wire::{
    BoardActorKindWire, BoardChangesStatusWire, BoardEventKindWire, BoardNotificationBatch,
    BoardNotificationEvent, BoardTrackWire,
};
use serde::{Deserialize, Serialize};

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

const GUEST_BIN: &str = env!("CARGO_BIN_EXE_beamshift-guest");
const DEAD_LOOPBACK_ADDR: &str = "127.0.0.1:1";
const DEAD_LOOPBACK_PORT: u16 = 1;

struct BoardNotifyBin {
    _dir: TempDir,
    path: PathBuf,
}

impl BoardNotifyBin {
    fn create() -> Result<Self, IntegrationError> {
        let dir = TempDir::new("beamshift-board-notify-bin")?;
        let path = dir.path.join("beamshift-board-notify");
        std::os::unix::fs::symlink(GUEST_BIN, &path)?;
        Ok(Self { _dir: dir, path })
    }
}

#[derive(Debug)]
enum IntegrationError {
    Io(io::Error),
    Json(serde_json::Error),
    Assertion(&'static str),
    NonUtf8FileName(OsString),
    ThreadPanicked { label: &'static str, detail: String },
}

impl fmt::Display for IntegrationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(formatter),
            Self::Json(err) => err.fmt(formatter),
            Self::Assertion(msg) => formatter.write_str(msg),
            Self::NonUtf8FileName(raw) => {
                write!(formatter, "non-UTF-8 filename: {}", raw.to_string_lossy())
            }
            Self::ThreadPanicked { label, detail } => {
                write!(formatter, "{label} panicked: {detail}")
            }
        }
    }
}

impl Error for IntegrationError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Json(err) => Some(err),
            Self::Assertion(_) | Self::NonUtf8FileName(_) | Self::ThreadPanicked { .. } => None,
        }
    }
}

impl From<io::Error> for IntegrationError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<serde_json::Error> for IntegrationError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}

fn panic_payload_detail(payload: &(dyn Any + Send + 'static)) -> String {
    if let Some(msg) = payload.downcast_ref::<&str>() {
        (*msg).to_owned()
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        msg.clone()
    } else {
        String::from("non-string panic payload")
    }
}

fn join_thread<T>(label: &'static str, handle: JoinHandle<T>) -> Result<T, IntegrationError> {
    handle
        .join()
        .map_err(|payload| IntegrationError::ThreadPanicked {
            label,
            detail: panic_payload_detail(&*payload),
        })
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Result<Self, io::Error> {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!("{prefix}-{}-{seq}", std::process::id()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.path)
            && err.kind() != io::ErrorKind::NotFound
        {
            beamshift_clipboard_shim::write_stderr_line(format_args!(
                "cleanup failed for {}: {err}",
                self.path.display()
            ));
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CursorJson {
    cursor: i64,
    #[serde(default)]
    stopped_by_user: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SessionJson {
    conversation_id: String,
    ls_address: String,
    csrf_token: String,
    cursor_path: PathBuf,
    #[serde(default)]
    is_subagent: bool,
}

#[derive(Serialize)]
struct McpConfigJson {
    url: String,
    token: String,
    events_url: String,
    notify_enabled: bool,
}

#[derive(Clone)]
enum MockLsReply {
    Http {
        status_line: &'static str,
        body: String,
    },
    StallUntilShutdown,
}

struct MockLsServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    shutdown_signal: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<JoinHandle<io::Result<Vec<String>>>>,
}

impl MockLsServer {
    fn spawn(status_line: &'static str, response_body: String) -> io::Result<Self> {
        Self::spawn_sequence(vec![MockLsReply::Http {
            status_line,
            body: response_body,
        }])
    }

    fn spawn_stalling() -> io::Result<Self> {
        Self::spawn_sequence(vec![MockLsReply::StallUntilShutdown])
    }

    fn spawn_sequence(replies: Vec<MockLsReply>) -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let shutdown_signal = Arc::new((Mutex::new(false), Condvar::new()));
        let signal_ref = Arc::clone(&shutdown_signal);
        let mut queue = VecDeque::from(replies);
        let fallback = queue.back().cloned().unwrap_or(MockLsReply::Http {
            status_line: "200 OK",
            body: String::from("{}"),
        });
        let handle = thread::spawn(move || -> io::Result<Vec<String>> {
            let mut requests = Vec::new();
            while !stop_flag.load(Ordering::Acquire) {
                let (mut stream, peer) = listener.accept()?;
                if !peer.ip().is_loopback() || stop_flag.load(Ordering::Acquire) {
                    break;
                }
                let raw_req = read_http_request(&mut stream)?;
                if raw_req.is_empty() {
                    continue;
                }
                requests.push(raw_req);
                let reply = queue.pop_front().unwrap_or_else(|| fallback.clone());
                match reply {
                    MockLsReply::Http { status_line, body } => {
                        let wire = format!(
                            "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        stream.write_all(wire.as_bytes())?;
                        stream.flush()?;
                    }
                    MockLsReply::StallUntilShutdown => {
                        let (lock, cvar) = &*signal_ref;
                        let mut done = match lock.lock() {
                            Ok(guard) => guard,
                            Err(poisoned) => poisoned.into_inner(),
                        };
                        while !*done {
                            done = match cvar.wait(done) {
                                Ok(guard) => guard,
                                Err(poisoned) => poisoned.into_inner(),
                            };
                        }
                    }
                }
            }
            Ok(requests)
        });
        Ok(Self {
            addr,
            stop,
            shutdown_signal,
            handle: Some(handle),
        })
    }

    fn signal_shutdown(&self) {
        self.stop.store(true, Ordering::Release);
        let (lock, cvar) = &*self.shutdown_signal;
        let mut done = match lock.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *done = true;
        cvar.notify_all();
    }

    fn wake_listener(&self) -> io::Result<()> {
        match TcpStream::connect(self.addr) {
            Ok(stream) => match stream.shutdown(Shutdown::Both) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == io::ErrorKind::NotConnected => Ok(()),
                Err(err) => Err(err),
            },
            Err(err) if err.kind() == io::ErrorKind::ConnectionRefused => Ok(()),
            Err(err) => Err(err),
        }
    }

    fn finish(mut self) -> Result<Vec<String>, IntegrationError> {
        self.signal_shutdown();
        self.wake_listener()?;
        let Some(handle) = self.handle.take() else {
            return Ok(Vec::new());
        };
        let captured = join_thread("mock LS thread", handle)??;
        Ok(captured)
    }
}

impl Drop for MockLsServer {
    fn drop(&mut self) {
        self.signal_shutdown();
        if self.handle.is_some()
            && let Err(err) = self.wake_listener()
        {
            beamshift_clipboard_shim::write_stderr_line(format_args!(
                "mock LS shutdown failed for {}: {err}",
                self.addr
            ));
        }
        if let Some(handle) = self.handle.take() {
            match handle.join() {
                Ok(Ok(requests)) => {
                    if !requests.is_empty() {
                        beamshift_clipboard_shim::write_stderr_line(format_args!(
                            "mock LS {} dropped with {} unread requests",
                            self.addr,
                            requests.len()
                        ));
                    }
                }
                Ok(Err(err)) => {
                    beamshift_clipboard_shim::write_stderr_line(format_args!(
                        "mock LS {} errored on drop: {err}",
                        self.addr
                    ));
                }
                Err(payload) => {
                    beamshift_clipboard_shim::write_stderr_line(format_args!(
                        "mock LS {} panicked on drop: {}",
                        self.addr,
                        panic_payload_detail(&*payload)
                    ));
                }
            }
        }
    }
}

fn read_http_request(stream: &mut TcpStream) -> io::Result<String> {
    let mut data = Vec::new();
    let mut buf = [0_u8; 4096];
    let mut header_end: Option<usize> = None;
    let mut expected_body_len: usize = 0;
    loop {
        let read = stream.read(&mut buf)?;
        if read == 0 {
            break;
        }
        data.extend_from_slice(&buf[..read]);
        if header_end.is_none()
            && let Some(pos) = find_header_end(&data)
        {
            header_end = Some(pos);
            let headers_text = String::from_utf8_lossy(&data[..pos]);
            expected_body_len = parse_content_length(&headers_text);
        }
        if let Some(end) = header_end
            && data.len() >= end + expected_body_len
        {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&data).into_owned())
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|pos| pos + 4)
}

fn parse_content_length(headers: &str) -> usize {
    headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.trim().eq_ignore_ascii_case("content-length") {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0)
}

fn agy_stub_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("agy-stub")
}

fn path_with_agy_stub() -> OsString {
    let stub = agy_stub_dir();
    let Some(existing) = env::var_os("PATH") else {
        return stub.into_os_string();
    };
    if existing.is_empty() {
        return stub.into_os_string();
    }
    let mut combined = stub.into_os_string();
    combined.push(":");
    combined.push(existing);
    combined
}

fn sample_batch(cursor: i64, summary: &str) -> BoardNotificationBatch {
    BoardNotificationBatch {
        status: BoardChangesStatusWire::ChangesAvailable,
        from_cursor: Some(cursor - 1),
        next_cursor: cursor,
        latest_cursor: cursor,
        has_more: false,
        events: vec![BoardNotificationEvent {
            seq: cursor,
            task_id: Some(168),
            parent_task_id: None,
            milestone_id: None,
            track: Some(BoardTrackWire::Manual),
            kind: BoardEventKindWire::CommentAdded,
            actor_kind: BoardActorKindWire::User,
            actor_label: String::from("User"),
            summary: summary.to_owned(),
            created_at: 1_700_000_000_000,
        }],
        formatted_markdown: format!(
            "### Board update (1 change, cursor #{cursor})\n- [#{cursor}] {summary} (by User)"
        ),
        summary: summary.to_owned(),
    }
}

fn empty_up_to_date_batch(cursor: i64) -> BoardNotificationBatch {
    BoardNotificationBatch {
        status: BoardChangesStatusWire::UpToDate,
        from_cursor: Some(cursor),
        next_cursor: cursor,
        latest_cursor: cursor,
        has_more: false,
        events: Vec::new(),
        formatted_markdown: String::new(),
        summary: String::new(),
    }
}

fn write_mcp_config(path: &Path, addr: &str, notify_enabled: bool) -> Result<(), IntegrationError> {
    let cfg = McpConfigJson {
        url: format!("http://{addr}/mcp"),
        token: String::from("board-token"),
        events_url: format!("http://{addr}/api/mcp/board-events"),
        notify_enabled,
    };
    fs::write(path, serde_json::to_vec(&cfg)?)?;
    Ok(())
}

fn register_via_cli(
    events_dir: &Path,
    app_data_dir: &Path,
    conversation_id: &str,
    ls_address: &str,
    csrf_token: &str,
) -> Result<(), IntegrationError> {
    let bin = BoardNotifyBin::create()?;
    let output = Command::new(&bin.path)
        .args(["agy-register", "--events-dir"])
        .arg(events_dir)
        .env("ANTIGRAVITY_CONVERSATION_ID", conversation_id)
        .env("ANTIGRAVITY_LS_ADDRESS", ls_address)
        .env("ANTIGRAVITY_CSRF_TOKEN", csrf_token)
        .env("ANTIGRAVITY_APP_DATA_DIR", app_data_dir)
        .output()?;
    if !output.status.success() {
        return Err(IntegrationError::Assertion("agy-register exited non-zero"));
    }
    Ok(())
}

struct CapturedBoardRequest {
    peer: SocketAddr,
    request_line: String,
}

fn spawn_mock_board_server(
    mcp_config_path: PathBuf,
    batches: &[BoardNotificationBatch],
) -> Result<JoinHandle<Result<Vec<CapturedBoardRequest>, IntegrationError>>, IntegrationError> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let addr_str = addr.to_string();
    write_mcp_config(&mcp_config_path, &addr_str, true)?;
    let encoded_batches: Vec<String> = batches
        .iter()
        .map(serde_json::to_string)
        .collect::<Result<_, _>>()?;
    let handle = thread::spawn(
        move || -> Result<Vec<CapturedBoardRequest>, IntegrationError> {
            let mut captured = Vec::new();
            for batch_json in encoded_batches {
                let (mut stream, peer) = listener.accept()?;
                let req = read_http_request(&mut stream)?;
                let request_line = req.lines().next().unwrap_or_default().to_owned();
                captured.push(CapturedBoardRequest { peer, request_line });
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{batch_json}",
                    batch_json.len()
                );
                stream.write_all(reply.as_bytes())?;
                stream.flush()?;
            }

            let (mut shutdown_stream, shutdown_peer) = listener.accept()?;
            let shutdown_req = read_http_request(&mut shutdown_stream)?;
            let shutdown_line = shutdown_req.lines().next().unwrap_or_default().to_owned();
            captured.push(CapturedBoardRequest {
                peer: shutdown_peer,
                request_line: shutdown_line,
            });
            write_mcp_config(&mcp_config_path, &addr_str, false)?;
            let body = r#"{"message":"disabled"}"#;
            let shutdown_reply = format!(
                "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            shutdown_stream.write_all(shutdown_reply.as_bytes())?;
            shutdown_stream.flush()?;
            Ok(captured)
        },
    );
    Ok(handle)
}

fn assert_board_requests_valid(captured: &[CapturedBoardRequest], expected_count: usize) {
    assert_eq!(captured.len(), expected_count);
    for item in captured {
        assert!(item.peer.ip().is_loopback());
        assert!(item.request_line.starts_with("GET /api/mcp/board-events"));
    }
}

fn list_dir_file_names(dir: &Path) -> Result<Vec<String>, IntegrationError> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(IntegrationError::NonUtf8FileName)?;
        names.push(name);
    }
    names.sort();
    Ok(names)
}

fn read_session_cursor(app_data_dir: &Path, conv_id: &str) -> Result<CursorJson, IntegrationError> {
    let path = app_data_dir
        .join("brain")
        .join(conv_id)
        .join("scratch")
        .join("beamshift_board_cursor.json");
    Ok(serde_json::from_str(&fs::read_to_string(path)?)?)
}

fn tracked_bash_env_template_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("guest")
        .join("agy-board-bash-env.sh")
}

fn render_tracked_bash_env_script(out_path: &Path, notify_bin: &str) -> io::Result<()> {
    let template = fs::read_to_string(tracked_bash_env_template_path())?;
    let rendered = template.replace("@notifyBin@", notify_bin);
    fs::write(out_path, rendered)
}

fn write_spy_notify_bin(path: &Path, marker_file: &Path) -> io::Result<()> {
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 0\n",
        marker_file.display()
    );
    fs::write(path, script)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
}

#[test]
fn cli_agy_register_writes_private_session_file_and_initializes_cursor()
-> Result<(), IntegrationError> {
    let events_dir = TempDir::new("beamshift-cli-reg-events")?;
    let app_data_dir = TempDir::new("beamshift-cli-reg-appdata")?;
    fs::write(events_dir.path.join("head.json"), "{\"cursor\":17}\n")?;

    register_via_cli(
        &events_dir.path,
        &app_data_dir.path,
        "conv-cli-1",
        "127.0.0.1:44111",
        "cli-secret",
    )?;

    let sessions_dir = events_dir.path.join("agy-sessions");
    assert_eq!(
        fs::symlink_metadata(&sessions_dir)?.permissions().mode() & 0o777,
        0o700
    );
    let session_file = sessions_dir.join("conv-cli-1_44111.json");
    assert_eq!(
        fs::symlink_metadata(&session_file)?.permissions().mode() & 0o777,
        0o600
    );
    let session: SessionJson = serde_json::from_str(&fs::read_to_string(&session_file)?)?;
    let expected_cursor = app_data_dir
        .path
        .join("brain")
        .join("conv-cli-1")
        .join("scratch")
        .join("beamshift_board_cursor.json");
    assert_eq!(session.cursor_path, expected_cursor);
    assert!(!session.is_subagent);

    let cursor: CursorJson = serde_json::from_str(&fs::read_to_string(&expected_cursor)?)?;
    assert_eq!(
        cursor,
        CursorJson {
            cursor: 17,
            stopped_by_user: false,
        }
    );
    Ok(())
}

#[test]
fn daemon_delivers_to_idle_agy_session_without_double_delivery() -> Result<(), IntegrationError> {
    let events_dir = TempDir::new("beamshift-daemon-idle-events")?;
    let app_data_dir = TempDir::new("beamshift-daemon-idle-appdata")?;
    let work_dir = TempDir::new("beamshift-daemon-idle-work")?;
    let mcp_config_path = work_dir.path.join("mcp.json");
    let stub_log = work_dir.path.join("agy-stub.log");
    let hook_out = work_dir.path.join("pre-invocation.out");

    fs::write(events_dir.path.join("head.json"), "{\"cursor\":10}\n")?;
    let idle_server = MockLsServer::spawn(
        "200 OK",
        String::from(r#"{"metadata":{},"state":{"runState":"RUN_STATE_IDLE"}}"#),
    )?;
    register_via_cli(
        &events_dir.path,
        &app_data_dir.path,
        "conv-idle",
        &idle_server.addr.to_string(),
        "tok-idle",
    )?;

    let batch = sample_batch(11, "Idle delivery test update");
    let board_handle = spawn_mock_board_server(mcp_config_path.clone(), &[batch])?;

    let idle_artifact_dir = app_data_dir.path.join("brain").join("conv-idle");
    let hook_payload = format!(
        r#"{{"hookEventName":"PreInvocation","conversationId":"conv-idle","artifactDirectoryPath":"{}"}}"#,
        idle_artifact_dir.display()
    );
    let bin = BoardNotifyBin::create()?;
    let output = Command::new(&bin.path)
        .args(["daemon", "--out-dir"])
        .arg(&events_dir.path)
        .env("PATH", path_with_agy_stub())
        .env("BEAMSHIFT_MCP_CONFIG", &mcp_config_path)
        .env("TEST_AGY_STUB_LOG", &stub_log)
        .env("TEST_AGY_STUB_HOOK_BIN", &bin.path)
        .env("TEST_AGY_STUB_HOOK_OUT", &hook_out)
        .env("TEST_AGY_STUB_HOOK_PAYLOAD", &hook_payload)
        .env("TEST_AGY_STUB_EVENTS_DIR", &events_dir.path)
        .output()?;

    assert!(output.status.success());
    let board_reqs = join_thread("board mock server thread", board_handle)??;
    assert_board_requests_valid(&board_reqs, 2);

    let idle_reqs = idle_server.finish()?;
    assert_eq!(idle_reqs.len(), 1);
    let probe_req = &idle_reqs[0];
    assert!(probe_req.starts_with("POST /product.v1.ConversationService/GetConversation HTTP/1.1"));
    let lower_probe = probe_req.to_ascii_lowercase();
    assert!(lower_probe.contains("connect-protocol-version: 1\r\n"));
    assert!(lower_probe.contains("x-antigravity-csrf-token: tok-idle\r\n"));
    assert!(probe_req.contains(r#"{"conversationId":"conv-idle"}"#));

    let log_text = fs::read_to_string(&stub_log)?;
    assert_eq!(log_text.matches("---END---").count(), 1);
    assert!(log_text.contains("CSRF_TOKEN=tok-idle\n"));
    assert!(log_text.contains(
        "ARG=agentapi\nARG=send-message\nARG=--title=Board update\nARG=--\nARG=conv-idle\n"
    ));
    assert!(log_text.contains("Idle delivery test update"));
    assert_eq!(fs::read_to_string(&hook_out)?.trim(), "{}");
    assert_eq!(
        read_session_cursor(&app_data_dir.path, "conv-idle")?,
        CursorJson {
            cursor: 11,
            stopped_by_user: false,
        }
    );
    Ok(())
}

#[test]
fn daemon_skips_stopped_busy_and_subagent_agy_sessions() -> Result<(), IntegrationError> {
    let events_dir = TempDir::new("beamshift-daemon-skip-events")?;
    let app_data_dir = TempDir::new("beamshift-daemon-skip-appdata")?;
    let work_dir = TempDir::new("beamshift-daemon-skip-work")?;
    let mcp_config_path = work_dir.path.join("mcp.json");
    let stub_log = work_dir.path.join("agy-stub.log");

    fs::write(events_dir.path.join("head.json"), "{\"cursor\":10}\n")?;
    let stopped_server = MockLsServer::spawn(
        "200 OK",
        String::from(r#"{"metadata":{},"state":{"runState":"RUN_STATE_IDLE"}}"#),
    )?;
    let busy_server = MockLsServer::spawn(
        "200 OK",
        String::from(r#"{"metadata":{},"state":{"runState":"RUN_STATE_RUNNING"}}"#),
    )?;
    let subagent_server = MockLsServer::spawn(
        "200 OK",
        String::from(
            r#"{"metadata":{"parentConversationId":"conv-parent"},"state":{"runState":"RUN_STATE_IDLE"}}"#,
        ),
    )?;
    let subagent_port = subagent_server.addr.port();

    register_via_cli(
        &events_dir.path,
        &app_data_dir.path,
        "conv-stopped",
        &stopped_server.addr.to_string(),
        "tok-stopped",
    )?;
    register_via_cli(
        &events_dir.path,
        &app_data_dir.path,
        "conv-busy",
        &busy_server.addr.to_string(),
        "tok-busy",
    )?;
    register_via_cli(
        &events_dir.path,
        &app_data_dir.path,
        "conv-sub",
        &subagent_server.addr.to_string(),
        "tok-sub",
    )?;

    let stopped_cursor_path = app_data_dir
        .path
        .join("brain")
        .join("conv-stopped")
        .join("scratch")
        .join("beamshift_board_cursor.json");
    fs::write(
        &stopped_cursor_path,
        serde_json::to_vec(&CursorJson {
            cursor: 10,
            stopped_by_user: true,
        })?,
    )?;

    let batch = sample_batch(11, "Skipped for non-eligible sessions");
    let board_handle = spawn_mock_board_server(mcp_config_path.clone(), &[batch])?;

    let output = Command::new(GUEST_BIN)
        .args(["beamshift-board-notify", "daemon", "--out-dir"])
        .arg(&events_dir.path)
        .env("PATH", path_with_agy_stub())
        .env("BEAMSHIFT_MCP_CONFIG", &mcp_config_path)
        .env("TEST_AGY_STUB_LOG", &stub_log)
        .output()?;

    assert!(output.status.success());
    let board_reqs = join_thread("board mock server thread", board_handle)??;
    assert_board_requests_valid(&board_reqs, 2);
    assert!(board_reqs[1].request_line.contains("wait_ms=3000"));
    assert_eq!(stopped_server.finish()?.len(), 1);
    assert_eq!(busy_server.finish()?.len(), 1);
    assert_eq!(subagent_server.finish()?.len(), 1);
    assert!(!stub_log.exists());

    assert_eq!(
        read_session_cursor(&app_data_dir.path, "conv-stopped")?,
        CursorJson {
            cursor: 10,
            stopped_by_user: true,
        }
    );
    assert_eq!(
        read_session_cursor(&app_data_dir.path, "conv-busy")?,
        CursorJson {
            cursor: 10,
            stopped_by_user: false,
        }
    );
    let subagent_file = events_dir
        .path
        .join("agy-sessions")
        .join(format!("conv-sub_{subagent_port}.json"));
    assert_eq!(
        fs::symlink_metadata(&subagent_file)?.permissions().mode() & 0o777,
        0o600
    );
    let subagent_reg: SessionJson = serde_json::from_str(&fs::read_to_string(&subagent_file)?)?;
    assert!(subagent_reg.is_subagent);
    Ok(())
}

#[test]
fn daemon_prunes_dead_and_unauthorized_agy_sessions() -> Result<(), IntegrationError> {
    let events_dir = TempDir::new("beamshift-daemon-prune-events")?;
    let app_data_dir = TempDir::new("beamshift-daemon-prune-appdata")?;
    let work_dir = TempDir::new("beamshift-daemon-prune-work")?;
    let mcp_config_path = work_dir.path.join("mcp.json");

    fs::write(events_dir.path.join("head.json"), "{\"cursor\":10}\n")?;
    let unauth_server = MockLsServer::spawn("401 Unauthorized", String::from("{}"))?;
    let forbidden_server = MockLsServer::spawn("403 Forbidden", String::from("{}"))?;
    let not_found_server = MockLsServer::spawn("404 Not Found", String::from("{}"))?;

    register_via_cli(
        &events_dir.path,
        &app_data_dir.path,
        "conv-401",
        &unauth_server.addr.to_string(),
        "tok-401",
    )?;
    register_via_cli(
        &events_dir.path,
        &app_data_dir.path,
        "conv-403",
        &forbidden_server.addr.to_string(),
        "tok-403",
    )?;
    register_via_cli(
        &events_dir.path,
        &app_data_dir.path,
        "conv-404",
        &not_found_server.addr.to_string(),
        "tok-404",
    )?;
    register_via_cli(
        &events_dir.path,
        &app_data_dir.path,
        "conv-dead",
        DEAD_LOOPBACK_ADDR,
        "tok-dead",
    )?;

    let batch = sample_batch(11, "Triggers stale session pruning");
    let board_handle = spawn_mock_board_server(mcp_config_path.clone(), &[batch])?;

    let output = Command::new(GUEST_BIN)
        .args(["beamshift-board-notify", "daemon", "--out-dir"])
        .arg(&events_dir.path)
        .env("PATH", path_with_agy_stub())
        .env("BEAMSHIFT_MCP_CONFIG", &mcp_config_path)
        .output()?;

    assert!(output.status.success());
    let board_reqs = join_thread("board mock server thread", board_handle)??;
    assert_board_requests_valid(&board_reqs, 2);
    assert_eq!(unauth_server.finish()?.len(), 1);
    assert_eq!(forbidden_server.finish()?.len(), 1);
    assert_eq!(not_found_server.finish()?.len(), 1);

    let remaining = list_dir_file_names(&events_dir.path.join("agy-sessions"))?;
    assert!(remaining.is_empty());
    Ok(())
}

#[test]
fn daemon_rolls_back_cursor_when_agy_send_message_fails() -> Result<(), IntegrationError> {
    let events_dir = TempDir::new("beamshift-daemon-fail-events")?;
    let app_data_dir = TempDir::new("beamshift-daemon-fail-appdata")?;
    let work_dir = TempDir::new("beamshift-daemon-fail-work")?;
    let mcp_config_path = work_dir.path.join("mcp.json");
    let stub_log = work_dir.path.join("agy-stub.log");

    fs::write(events_dir.path.join("head.json"), "{\"cursor\":20}\n")?;
    let idle_server = MockLsServer::spawn(
        "200 OK",
        String::from(r#"{"metadata":{},"state":{"runState":"RUN_STATE_IDLE"}}"#),
    )?;
    register_via_cli(
        &events_dir.path,
        &app_data_dir.path,
        "conv-fail",
        &idle_server.addr.to_string(),
        "tok-fail",
    )?;

    let batch = sample_batch(21, "Should roll back on failure");
    let board_handle = spawn_mock_board_server(mcp_config_path.clone(), &[batch])?;

    let output = Command::new(GUEST_BIN)
        .args(["beamshift-board-notify", "daemon", "--out-dir"])
        .arg(&events_dir.path)
        .env("PATH", path_with_agy_stub())
        .env("BEAMSHIFT_MCP_CONFIG", &mcp_config_path)
        .env("TEST_AGY_STUB_LOG", &stub_log)
        .env("TEST_AGY_STUB_EXIT_CODE", "1")
        .output()?;

    assert!(output.status.success());
    let board_reqs = join_thread("board mock server thread", board_handle)??;
    assert_board_requests_valid(&board_reqs, 2);
    assert_eq!(idle_server.finish()?.len(), 1);

    let log_text = fs::read_to_string(&stub_log)?;
    assert_eq!(log_text.matches("---END---").count(), 1);

    let cursor = read_session_cursor(&app_data_dir.path, "conv-fail")?;
    assert_eq!(
        cursor,
        CursorJson {
            cursor: 20,
            stopped_by_user: false,
        }
    );
    Ok(())
}

#[test]
fn daemon_delivers_pending_events_and_prunes_dead_sessions_on_startup()
-> Result<(), IntegrationError> {
    let events_dir = TempDir::new("beamshift-daemon-startup-events")?;
    let app_data_dir = TempDir::new("beamshift-daemon-startup-appdata")?;
    let work_dir = TempDir::new("beamshift-daemon-startup-work")?;
    let mcp_config_path = work_dir.path.join("mcp.json");
    let stub_log = work_dir.path.join("agy-stub.log");

    fs::write(events_dir.path.join("head.json"), "{\"cursor\":30}\n")?;
    let idle_server = MockLsServer::spawn(
        "200 OK",
        String::from(r#"{"metadata":{},"state":{"runState":"RUN_STATE_IDLE"}}"#),
    )?;

    register_via_cli(
        &events_dir.path,
        &app_data_dir.path,
        "conv-startup-idle",
        &idle_server.addr.to_string(),
        "tok-startup",
    )?;
    register_via_cli(
        &events_dir.path,
        &app_data_dir.path,
        "conv-startup-dead",
        DEAD_LOOPBACK_ADDR,
        "tok-dead",
    )?;

    let pending_batch = sample_batch(31, "Pending before daemon restart");
    fs::write(
        events_dir.path.join("events.ndjson"),
        format!("{}\n", serde_json::to_string(&pending_batch)?),
    )?;
    fs::write(events_dir.path.join("head.json"), "{\"cursor\":31}\n")?;
    let board_handle = spawn_mock_board_server(mcp_config_path.clone(), &[])?;

    let output = Command::new(GUEST_BIN)
        .args(["beamshift-board-notify", "daemon", "--out-dir"])
        .arg(&events_dir.path)
        .env("PATH", path_with_agy_stub())
        .env("BEAMSHIFT_MCP_CONFIG", &mcp_config_path)
        .env("TEST_AGY_STUB_LOG", &stub_log)
        .output()?;

    assert!(output.status.success());
    let board_reqs = join_thread("board mock server thread", board_handle)??;
    assert_board_requests_valid(&board_reqs, 1);
    assert_eq!(idle_server.finish()?.len(), 1);

    let log_text = fs::read_to_string(&stub_log)?;
    assert_eq!(log_text.matches("---END---").count(), 1);
    assert!(log_text.contains("Pending before daemon restart"));
    assert!(
        !events_dir
            .path
            .join("agy-sessions")
            .join(format!("conv-startup-dead_{DEAD_LOOPBACK_PORT}.json"))
            .exists()
    );
    Ok(())
}

#[test]
fn daemon_does_not_deliver_on_startup_when_notify_disabled() -> Result<(), IntegrationError> {
    let events_dir = TempDir::new("beamshift-daemon-disabled-events")?;
    let app_data_dir = TempDir::new("beamshift-daemon-disabled-appdata")?;
    let work_dir = TempDir::new("beamshift-daemon-disabled-work")?;
    let mcp_config_path = work_dir.path.join("mcp.json");
    let stub_log = work_dir.path.join("agy-stub.log");

    fs::write(events_dir.path.join("head.json"), "{\"cursor\":30}\n")?;
    let idle_server = MockLsServer::spawn(
        "200 OK",
        String::from(r#"{"metadata":{},"state":{"runState":"RUN_STATE_IDLE"}}"#),
    )?;
    register_via_cli(
        &events_dir.path,
        &app_data_dir.path,
        "conv-disabled",
        &idle_server.addr.to_string(),
        "tok-disabled",
    )?;

    let pending_batch = sample_batch(31, "Must not deliver while disabled");
    fs::write(
        events_dir.path.join("events.ndjson"),
        format!("{}\n", serde_json::to_string(&pending_batch)?),
    )?;
    fs::write(events_dir.path.join("head.json"), "{\"cursor\":31}\n")?;
    write_mcp_config(&mcp_config_path, DEAD_LOOPBACK_ADDR, false)?;

    let output = Command::new(GUEST_BIN)
        .args(["beamshift-board-notify", "daemon", "--out-dir"])
        .arg(&events_dir.path)
        .env("PATH", path_with_agy_stub())
        .env("BEAMSHIFT_MCP_CONFIG", &mcp_config_path)
        .env("TEST_AGY_STUB_LOG", &stub_log)
        .output()?;

    assert!(output.status.success());
    assert!(idle_server.finish()?.is_empty());
    assert!(!stub_log.exists());
    assert_eq!(
        read_session_cursor(&app_data_dir.path, "conv-disabled")?,
        CursorJson {
            cursor: 30,
            stopped_by_user: false,
        }
    );
    Ok(())
}

#[test]
fn daemon_keeps_session_and_retries_on_http_500_and_probe_timeout() -> Result<(), IntegrationError>
{
    let events_dir = TempDir::new("beamshift-daemon-transient-events")?;
    let app_data_dir = TempDir::new("beamshift-daemon-transient-appdata")?;
    let work_dir = TempDir::new("beamshift-daemon-transient-work")?;
    let mcp_config_path = work_dir.path.join("mcp.json");
    let stub_log = work_dir.path.join("agy-stub.log");

    fs::write(events_dir.path.join("head.json"), "{\"cursor\":40}\n")?;
    let server_500 = MockLsServer::spawn("500 Internal Server Error", String::from("{}"))?;
    let slow_server = MockLsServer::spawn_stalling()?;
    let port_500 = server_500.addr.port();
    let port_slow = slow_server.addr.port();

    register_via_cli(
        &events_dir.path,
        &app_data_dir.path,
        "conv-500",
        &server_500.addr.to_string(),
        "tok-500",
    )?;
    register_via_cli(
        &events_dir.path,
        &app_data_dir.path,
        "conv-slow",
        &slow_server.addr.to_string(),
        "tok-slow",
    )?;

    let batch = sample_batch(41, "Transient probe error update");
    let board_handle = spawn_mock_board_server(mcp_config_path.clone(), &[batch])?;

    let output = Command::new(GUEST_BIN)
        .args(["beamshift-board-notify", "daemon", "--out-dir"])
        .arg(&events_dir.path)
        .env("PATH", path_with_agy_stub())
        .env("BEAMSHIFT_MCP_CONFIG", &mcp_config_path)
        .env("TEST_AGY_STUB_LOG", &stub_log)
        .output()?;

    assert!(output.status.success());
    let board_reqs = join_thread("board mock server thread", board_handle)??;
    assert_board_requests_valid(&board_reqs, 2);
    assert!(board_reqs[1].request_line.contains("wait_ms=3000"));
    assert_eq!(server_500.finish()?.len(), 1);
    assert_eq!(slow_server.finish()?.len(), 1);
    assert!(!stub_log.exists());

    let remaining = list_dir_file_names(&events_dir.path.join("agy-sessions"))?;
    assert_eq!(
        remaining,
        vec![
            format!("conv-500_{port_500}.json"),
            format!("conv-slow_{port_slow}.json"),
        ]
    );
    Ok(())
}

#[test]
fn daemon_retries_busy_session_and_delivers_once_idle() -> Result<(), IntegrationError> {
    let events_dir = TempDir::new("beamshift-daemon-retry-events")?;
    let app_data_dir = TempDir::new("beamshift-daemon-retry-appdata")?;
    let work_dir = TempDir::new("beamshift-daemon-retry-work")?;
    let mcp_config_path = work_dir.path.join("mcp.json");
    let stub_log = work_dir.path.join("agy-stub.log");

    fs::write(events_dir.path.join("head.json"), "{\"cursor\":50}\n")?;
    let transitioning_server = MockLsServer::spawn_sequence(vec![
        MockLsReply::Http {
            status_line: "200 OK",
            body: String::from(r#"{"metadata":{},"state":{"runState":"RUN_STATE_RUNNING"}}"#),
        },
        MockLsReply::Http {
            status_line: "200 OK",
            body: String::from(r#"{"metadata":{},"state":{"runState":"RUN_STATE_IDLE"}}"#),
        },
    ])?;

    register_via_cli(
        &events_dir.path,
        &app_data_dir.path,
        "conv-transition",
        &transitioning_server.addr.to_string(),
        "tok-transition",
    )?;

    let batches = [
        sample_batch(51, "Arrived while busy"),
        empty_up_to_date_batch(51),
    ];
    let board_handle = spawn_mock_board_server(mcp_config_path.clone(), &batches)?;

    let output = Command::new(GUEST_BIN)
        .args(["beamshift-board-notify", "daemon", "--out-dir"])
        .arg(&events_dir.path)
        .env("PATH", path_with_agy_stub())
        .env("BEAMSHIFT_MCP_CONFIG", &mcp_config_path)
        .env("TEST_AGY_STUB_LOG", &stub_log)
        .output()?;

    assert!(output.status.success());
    let board_reqs = join_thread("board mock server thread", board_handle)??;
    assert_board_requests_valid(&board_reqs, 3);
    assert!(board_reqs[0].request_line.contains("wait_ms=25000"));
    assert!(board_reqs[1].request_line.contains("wait_ms=3000"));
    assert!(board_reqs[2].request_line.contains("wait_ms=25000"));
    assert_eq!(transitioning_server.finish()?.len(), 2);

    let log_text = fs::read_to_string(&stub_log)?;
    assert_eq!(log_text.matches("---END---").count(), 1);
    assert!(log_text.contains("Arrived while busy"));
    assert_eq!(
        read_session_cursor(&app_data_dir.path, "conv-transition")?,
        CursorJson {
            cursor: 51,
            stopped_by_user: false,
        }
    );
    Ok(())
}

#[test]
fn bash_env_script_fast_path_and_strict_validation() -> Result<(), IntegrationError> {
    let events_dir = TempDir::new("beamshift-bashenv-clean-events")?;
    let script_dir = TempDir::new("beamshift-bashenv-clean-script")?;
    let marker_file = script_dir.path.join("spy-invocations.log");
    let spy_bin = script_dir.path.join("spy-notify");
    write_spy_notify_bin(&spy_bin, &marker_file)?;
    let script_path = script_dir.path.join("agy-board-bash-env.sh");
    render_tracked_bash_env_script(&script_path, &spy_bin.display().to_string())?;

    let outside_agy = Command::new("bash")
        .args([
            "-eu",
            "-c",
            r#"printf '%s|%s|%s\n' "${BASH_ENV-UNSET}" "${BASH_REMATCH-UNSET}" "$(declare -F)"; bash -c 'printf "%s\n" "${BASH_ENV-UNSET}"'"#,
        ])
        .env("BASH_ENV", &script_path)
        .env("BEAMSHIFT_BOARD_EVENTS_DIR", &events_dir.path)
        .env_remove("ANTIGRAVITY_LS_ADDRESS")
        .env_remove("ANTIGRAVITY_CSRF_TOKEN")
        .env_remove("ANTIGRAVITY_CONVERSATION_ID")
        .output()?;
    assert!(outside_agy.status.success());
    assert_eq!(
        String::from_utf8_lossy(&outside_agy.stdout),
        "UNSET|UNSET|\nUNSET\n"
    );
    assert!(outside_agy.stderr.is_empty());
    assert!(!marker_file.exists());

    let custom_preserved = Command::new("bash")
        .args([
            "-eu",
            "-c",
            r#"source "$1"; printf '%s|%s\n' "${BASH_ENV-UNSET}" "${BASH_REMATCH-UNSET}""#,
            "_",
        ])
        .arg(&script_path)
        .env("BASH_ENV", "/custom/user/env.sh")
        .env("BEAMSHIFT_BOARD_EVENTS_DIR", &events_dir.path)
        .env_remove("ANTIGRAVITY_LS_ADDRESS")
        .env_remove("ANTIGRAVITY_CSRF_TOKEN")
        .env_remove("ANTIGRAVITY_CONVERSATION_ID")
        .output()?;
    assert!(custom_preserved.status.success());
    assert_eq!(
        String::from_utf8_lossy(&custom_preserved.stdout),
        "/custom/user/env.sh|UNSET\n"
    );

    for (conv_id, ls_addr) in [
        ("conv-non-loopback", "example.com:9999"),
        ("conv-port-zero", "127.0.0.1:0"),
        ("conv-leading-zero", "127.0.0.1:08080"),
        ("conv-port-high", "127.0.0.1:70000"),
        ("conv-port-overflow", "127.0.0.1:18446744073709551617"),
        ("conv-extra-colon", "127.0.0.1:8080:9090"),
        ("-leading-dash", "127.0.0.1:41234"),
        ("../escape", "127.0.0.1:41234"),
    ] {
        let rejected = Command::new("bash")
            .args([
                "-eu",
                "-c",
                r#"printf '%s|%s\n' "ok" "${BASH_REMATCH-UNSET}""#,
            ])
            .env("BASH_ENV", &script_path)
            .env("BEAMSHIFT_BOARD_EVENTS_DIR", &events_dir.path)
            .env("ANTIGRAVITY_CONVERSATION_ID", conv_id)
            .env("ANTIGRAVITY_LS_ADDRESS", ls_addr)
            .env("ANTIGRAVITY_CSRF_TOKEN", "tok")
            .output()?;
        assert!(rejected.status.success());
        assert_eq!(String::from_utf8_lossy(&rejected.stdout), "ok|UNSET\n");
        assert!(rejected.stderr.is_empty());
    }
    assert!(!marker_file.exists());
    Ok(())
}

#[test]
fn bash_env_script_registers_once_hides_token_in_xtrace_and_preserves_bash_rematch()
-> Result<(), IntegrationError> {
    let events_dir = TempDir::new("beamshift-bashenv-reg-events")?;
    let app_data_dir = TempDir::new("beamshift-bashenv-reg-appdata")?;
    let script_dir = TempDir::new("beamshift-bashenv-reg-script")?;
    let bin = BoardNotifyBin::create()?;
    let script_path = script_dir.path.join("agy-board-bash-env.sh");
    render_tracked_bash_env_script(&script_path, &bin.path.display().to_string())?;

    let secret_token = "csrf-secret-must-never-appear-in-xtrace";
    let first_agy = Command::new("bash")
        .args([
            "-eux",
            "-c",
            r#"printf '%s|%s\n' "${BASH_ENV-UNSET}" "${BASH_REMATCH-UNSET}""#,
        ])
        .env("BASH_ENV", &script_path)
        .env("BEAMSHIFT_BOARD_EVENTS_DIR", &events_dir.path)
        .env("ANTIGRAVITY_CONVERSATION_ID", "conv-bash-1")
        .env("ANTIGRAVITY_LS_ADDRESS", "127.0.0.1:45123")
        .env("ANTIGRAVITY_CSRF_TOKEN", secret_token)
        .env("ANTIGRAVITY_APP_DATA_DIR", &app_data_dir.path)
        .output()?;
    assert!(first_agy.status.success());
    assert_eq!(String::from_utf8_lossy(&first_agy.stdout), "UNSET|UNSET\n");
    let xtrace_stderr = String::from_utf8_lossy(&first_agy.stderr);
    assert!(!xtrace_stderr.contains(secret_token));
    assert!(
        events_dir
            .path
            .join("agy-sessions")
            .join("conv-bash-1_45123.json")
            .exists()
    );

    let marker_file = script_dir.path.join("must-not-be-created");
    let spy_bin = script_dir.path.join("spy-notify-second");
    write_spy_notify_bin(&spy_bin, &marker_file)?;
    let second_script = script_dir.path.join("agy-board-bash-env-second.sh");
    render_tracked_bash_env_script(&second_script, &spy_bin.display().to_string())?;

    let second_agy = Command::new("bash")
        .args([
            "-eu",
            "-c",
            r#"printf '%s|%s\n' "fast" "${BASH_REMATCH-UNSET}""#,
        ])
        .env("BASH_ENV", &second_script)
        .env("BEAMSHIFT_BOARD_EVENTS_DIR", &events_dir.path)
        .env("ANTIGRAVITY_CONVERSATION_ID", "conv-bash-1")
        .env("ANTIGRAVITY_LS_ADDRESS", "127.0.0.1:45123")
        .env("ANTIGRAVITY_CSRF_TOKEN", secret_token)
        .output()?;
    assert!(second_agy.status.success());
    assert_eq!(String::from_utf8_lossy(&second_agy.stdout), "fast|UNSET\n");
    assert!(second_agy.stderr.is_empty());
    assert!(!marker_file.exists());
    Ok(())
}
