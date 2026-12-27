// SPDX-License-Identifier: AGPL-3.0-only

use std::any::Any;
use std::error::Error;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Cursor, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use beamshift_guest_wire::{
    BoardActorKindWire, BoardChangesStatusWire, BoardEventKindWire, BoardNotificationBatch,
    BoardNotificationEvent, BoardTrackWire,
};
use serde_json::Value;

use crate::ShimError;
use crate::mcp_client::McpConfig;

use super::agy_hook::{
    AGY_CURSOR_FILE_NAME, AgyHookInput, FALLBACK_CURSORS_DIR_NAME, SCRATCH_DIR_NAME,
    fallback_agy_cursor_dir, resolve_agy_cursor_path,
};
use super::agy_sessions::{
    AGY_SESSIONS_DIR_NAME, AgyRegisterError, AgySessionRegistration, deliver_to_idle_agy_sessions,
    parse_loopback_ls_address, register_agy_session, validate_conversation_id, validate_csrf_token,
};
use super::{
    CursorPathError, CursorState, EVENTS_FILE_NAME, HEAD_FILE_NAME, PRIVATE_FILE_MODE,
    StoppedPolicy, apply_fetched_batch, claim_unseen_markdown, combine_batch_markdown_bounded,
    derive_board_events_url, fetch_board_events_batch, read_all_stored_batches, read_cursor_state,
    rollback_claimed_cursor, run_agy_hook_io, store_batch_atomic, with_cursor_lock,
    write_bounded_batches_atomic, write_json_atomic, write_json_atomic_mode,
};

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
enum NotifyTestError {
    Io(io::Error),
    Json(serde_json::Error),
    Shim(ShimError),
    Register(AgyRegisterError),
    Assertion(&'static str),
    ThreadPanicked { label: &'static str, detail: String },
}

impl std::fmt::Display for NotifyTestError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => err.fmt(formatter),
            Self::Json(err) => err.fmt(formatter),
            Self::Shim(err) => err.fmt(formatter),
            Self::Register(err) => err.fmt(formatter),
            Self::Assertion(msg) => formatter.write_str(msg),
            Self::ThreadPanicked { label, detail } => {
                write!(formatter, "{label} panicked: {detail}")
            }
        }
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

fn join_thread<T>(
    label: &'static str,
    handle: thread::JoinHandle<T>,
) -> Result<T, NotifyTestError> {
    handle
        .join()
        .map_err(|payload| NotifyTestError::ThreadPanicked {
            label,
            detail: panic_payload_detail(&*payload),
        })
}

impl From<io::Error> for NotifyTestError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<serde_json::Error> for NotifyTestError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}

impl From<ShimError> for NotifyTestError {
    fn from(value: ShimError) -> Self {
        Self::Shim(value)
    }
}

impl From<AgyRegisterError> for NotifyTestError {
    fn from(value: AgyRegisterError) -> Self {
        Self::Register(value)
    }
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Result<Self, io::Error> {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("{prefix}-{}-{seq}", std::process::id()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.path)
            && err.kind() != io::ErrorKind::NotFound
        {
            crate::write_stderr_line(format_args!(
                "cleanup failed for {}: {err}",
                self.path.display()
            ));
        }
    }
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
            task_id: Some(34),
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

fn run_hook(events_dir: &Path, payload: &str) -> Result<Value, NotifyTestError> {
    let mut reader = Cursor::new(payload.as_bytes());
    let mut out = Vec::new();
    run_agy_hook_io(events_dir, &mut reader, &mut out)?;
    Ok(serde_json::from_slice(&out)?)
}

#[test]
fn derives_board_events_url_from_mcp_url() {
    assert_eq!(
        derive_board_events_url("http://host.internal:4242/mcp"),
        "http://host.internal:4242/api/mcp/board-events"
    );
    assert_eq!(
        derive_board_events_url("http://host.internal:4242/mcp/"),
        "http://host.internal:4242/api/mcp/board-events"
    );
    assert_eq!(
        derive_board_events_url("http://host.internal:4242"),
        "http://host.internal:4242/api/mcp/board-events"
    );
}

#[test]
fn agy_hook_session_start_and_pre_invocation_lifecycle() -> Result<(), NotifyTestError> {
    let events_dir = TempDir::new("beamshift-agy-events")?;
    let artifact_dir = TempDir::new("beamshift-agy-artifact")?;
    let artifact_str = artifact_dir.path.to_string_lossy();

    store_batch_atomic(
        &events_dir.path.join(EVENTS_FILE_NAME),
        &sample_batch(5, "Old event before session"),
    )?;
    write_json_atomic(
        &events_dir.path.join(HEAD_FILE_NAME),
        &CursorState {
            cursor: 5,
            stopped_by_user: false,
        },
    )?;

    let start_out = run_hook(
        &events_dir.path,
        &format!(
            r#"{{"hookEventName":"SessionStart","conversationId":"conv-1","artifactDirectoryPath":"{artifact_str}"}}"#
        ),
    )?;
    assert_eq!(start_out, serde_json::json!({}));

    let pre_empty = run_hook(
        &events_dir.path,
        &format!(
            r#"{{"hookEventName":"PreInvocation","conversationId":"conv-1","artifactDirectoryPath":"{artifact_str}"}}"#
        ),
    )?;
    assert_eq!(pre_empty, serde_json::json!({}));

    store_batch_atomic(
        &events_dir.path.join(EVENTS_FILE_NAME),
        &sample_batch(6, "User answered request on #34"),
    )?;
    write_json_atomic(
        &events_dir.path.join(HEAD_FILE_NAME),
        &CursorState {
            cursor: 6,
            stopped_by_user: false,
        },
    )?;

    let pre_update = run_hook(
        &events_dir.path,
        &format!(
            r#"{{"hookEventName":"PreInvocation","conversationId":"conv-1","artifactDirectoryPath":"{artifact_str}"}}"#
        ),
    )?;
    let step = pre_update
        .get("injectSteps")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|item| item.get("systemMessage"))
        .ok_or(NotifyTestError::Assertion(
            "missing injectSteps.systemMessage",
        ))?;
    let model_msg = step
        .get("systemMessage")
        .and_then(Value::as_str)
        .ok_or(NotifyTestError::Assertion("missing systemMessage text"))?;
    assert!(step.get("metadata").is_none());
    assert_eq!(step.as_object().map(serde_json::Map::len), Some(1));
    assert!(model_msg.starts_with("Beamshift board notification:\n\n"));
    assert!(model_msg.contains("User answered request on #34"));
    assert!(model_msg.contains("cursor #6"));

    let pre_after_seen = run_hook(
        &events_dir.path,
        &format!(
            r#"{{"hookEventName":"PreInvocation","conversationId":"conv-1","artifactDirectoryPath":"{artifact_str}"}}"#
        ),
    )?;
    assert_eq!(pre_after_seen, serde_json::json!({}));

    Ok(())
}

#[test]
fn agy_hook_stop_only_continues_on_normal_termination() -> Result<(), NotifyTestError> {
    let events_dir = TempDir::new("beamshift-agy-stop")?;
    let artifact_dir = TempDir::new("beamshift-agy-stop-artifact")?;
    let artifact_str = artifact_dir.path.to_string_lossy();

    write_json_atomic(
        &events_dir.path.join(HEAD_FILE_NAME),
        &CursorState {
            cursor: 6,
            stopped_by_user: false,
        },
    )?;
    let start_out = run_hook(
        &events_dir.path,
        &format!(
            r#"{{"hookEventName":"SessionStart","conversationId":"conv-stop","artifactDirectoryPath":"{artifact_str}"}}"#
        ),
    )?;
    assert_eq!(start_out, serde_json::json!({}));

    store_batch_atomic(
        &events_dir.path.join(EVENTS_FILE_NAME),
        &sample_batch(7, "PM moved #34 to in_review"),
    )?;
    write_json_atomic(
        &events_dir.path.join(HEAD_FILE_NAME),
        &CursorState {
            cursor: 7,
            stopped_by_user: false,
        },
    )?;

    for blocked_payload in [
        format!(
            r#"{{"hookEventName":"Stop","conversationId":"conv-stop","artifactDirectoryPath":"{artifact_str}","continuationActive":true,"terminationReason":"NO_TOOL_CALL"}}"#
        ),
        format!(
            r#"{{"hookEventName":"Stop","conversationId":"conv-stop","artifactDirectoryPath":"{artifact_str}","continuationActive":false,"terminationReason":"USER_CANCELED"}}"#
        ),
        format!(
            r#"{{"hookEventName":"Stop","conversationId":"conv-stop","artifactDirectoryPath":"{artifact_str}","continuationActive":false,"terminationReason":"ERROR"}}"#
        ),
        format!(
            r#"{{"hookEventName":"Stop","conversationId":"conv-stop","artifactDirectoryPath":"{artifact_str}","continuationActive":false,"terminationReason":"MAX_INVOCATIONS"}}"#
        ),
        format!(
            r#"{{"hookEventName":"Stop","conversationId":"conv-stop","artifactDirectoryPath":"{artifact_str}","continuationActive":false}}"#
        ),
    ] {
        let out = run_hook(&events_dir.path, &blocked_payload)?;
        assert_eq!(out, serde_json::json!({}));
    }

    let stop_continue = run_hook(
        &events_dir.path,
        &format!(
            r#"{{"hookEventName":"Stop","conversationId":"conv-stop","artifactDirectoryPath":"{artifact_str}","continuationActive":false,"terminationReason":"NO_TOOL_CALL"}}"#
        ),
    )?;
    assert_eq!(
        stop_continue.get("decision").and_then(Value::as_str),
        Some("continue")
    );
    let reason = stop_continue
        .get("reason")
        .and_then(Value::as_str)
        .ok_or(NotifyTestError::Assertion("missing stop reason"))?;
    assert!(reason.contains("PM moved #34 to in_review"));

    let stop_again = run_hook(
        &events_dir.path,
        &format!(
            r#"{{"hookEventName":"Stop","conversationId":"conv-stop","artifactDirectoryPath":"{artifact_str}","continuationActive":false,"terminationReason":"NO_TOOL_CALL"}}"#
        ),
    )?;
    assert_eq!(stop_again, serde_json::json!({}));

    Ok(())
}

#[test]
fn bounded_atomic_store_deduplicates_evicts_oldest_and_handles_db_reset()
-> Result<(), NotifyTestError> {
    let dir = TempDir::new("beamshift-bounded-store")?;
    let events_path = dir.path.join(EVENTS_FILE_NAME);
    let head_path = dir.path.join(HEAD_FILE_NAME);
    let mut cursor: Option<i64> = None;

    let b1 = sample_batch(10, "First");
    let b2 = sample_batch(11, "Second");
    let b2_dup = sample_batch(11, "Second updated");

    apply_fetched_batch(&events_path, &head_path, &mut cursor, &b1)?;
    apply_fetched_batch(&events_path, &head_path, &mut cursor, &b2)?;
    apply_fetched_batch(&events_path, &head_path, &mut cursor, &b2_dup)?;
    assert_eq!(cursor, Some(11));

    let stored = read_all_stored_batches(&events_path);
    assert_eq!(stored.len(), 2);
    assert_eq!(stored[1].summary, "Second updated");

    write_bounded_batches_atomic(
        &events_path,
        &[b1, b2, sample_batch(12, "Third")],
        2,
        1024 * 1024,
    )?;
    let trimmed = read_all_stored_batches(&events_path);
    assert_eq!(trimmed.len(), 2);
    assert_eq!(trimmed[0].next_cursor, 11);
    assert_eq!(trimmed[1].next_cursor, 12);

    let reset_batch = BoardNotificationBatch {
        status: BoardChangesStatusWire::UpToDate,
        from_cursor: Some(11),
        next_cursor: 3,
        latest_cursor: 3,
        has_more: false,
        events: Vec::new(),
        formatted_markdown: String::new(),
        summary: String::from("Reset"),
    };
    apply_fetched_batch(&events_path, &head_path, &mut cursor, &reset_batch)?;
    assert_eq!(cursor, Some(3));
    assert_eq!(
        read_all_stored_batches(&events_path),
        [] as [beamshift_guest_wire::BoardNotificationBatch; 0]
    );

    Ok(())
}

#[test]
fn combine_markdown_caps_size_and_points_to_board_get_changes() {
    let b1 = sample_batch(20, "Old batch one with enough text");
    let b2 = sample_batch(21, "Old batch two with enough text");
    let b3 = sample_batch(22, "Newest batch kept");

    let combined = combine_batch_markdown_bounded(&[b1, b2, b3], 19, 120);
    assert!(combined.contains("2 earlier board update batch(es) omitted"));
    assert!(combined.contains("board_get_changes(after_cursor: 19)"));
    assert!(combined.contains("Newest batch kept"));
    assert!(!combined.contains("Old batch one"));
}

#[test]
fn agy_fallback_cursor_path_lives_under_events_dir_agy_cursors() -> Result<(), NotifyTestError> {
    let events_dir = TempDir::new("beamshift-agy-fallback")?;
    let input = AgyHookInput {
        hook_event_name: Some(String::from("SessionStart")),
        conversation_id: Some(String::from("conv/1:2")),
        artifact_directory_path: None,
        continuation_active: None,
        termination_reason: None,
    };
    let resolved = resolve_agy_cursor_path(&events_dir.path, &input)
        .ok_or(NotifyTestError::Assertion("expected fallback cursor path"))?;
    assert_eq!(
        resolved,
        events_dir
            .path
            .join(FALLBACK_CURSORS_DIR_NAME)
            .join("conv_1_2.json")
    );

    let out = run_hook(
        &events_dir.path,
        r#"{"hookEventName":"SessionStart","conversationId":"conv/1:2"}"#,
    )?;
    assert_eq!(out, serde_json::json!({}));
    let fallback_dir = fallback_agy_cursor_dir(&events_dir.path);
    assert_eq!(
        fs::symlink_metadata(&fallback_dir)?.permissions().mode() & 0o777,
        0o700
    );
    assert!(resolved.exists());
    Ok(())
}

#[test]
fn fetch_board_events_batch_prefers_explicit_events_url() -> Result<(), NotifyTestError> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let expected_batch = sample_batch(11, "Mock event");
    let response_json = serde_json::to_string(&expected_batch)?;

    let server = thread::spawn(move || -> io::Result<String> {
        let (mut stream, _) = listener.accept()?;
        let mut buf = [0_u8; 4096];
        let read = stream.read(&mut buf)?;
        let req = String::from_utf8_lossy(&buf[..read]).into_owned();
        let http = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            response_json.len(),
            response_json
        );
        stream.write_all(http.as_bytes())?;
        stream.flush()?;
        Ok(req)
    });

    let config = McpConfig {
        url: format!("http://{addr}/ignored-mcp"),
        token: String::from("test-jwt-token"),
        events_url: Some(format!("http://{addr}/api/mcp/board-events")),
        notify_enabled: true,
    };
    let batch = fetch_board_events_batch(&config, Some(10), 5000, 1500)?;
    let captured = join_thread("mock server thread", server)??;

    assert!(
        captured.starts_with(
            "GET /api/mcp/board-events?after=10&wait_ms=5000&debounce_ms=1500 HTTP/1.1"
        )
    );
    assert!(
        captured
            .to_ascii_lowercase()
            .contains("authorization: bearer test-jwt-token\r\n")
    );
    assert_eq!(batch, expected_batch);

    Ok(())
}

#[test]
fn agy_register_writes_private_session_and_initializes_cursor() -> Result<(), NotifyTestError> {
    let events_dir = TempDir::new("beamshift-agy-reg-events")?;
    let app_data_dir = TempDir::new("beamshift-agy-reg-appdata")?;
    write_json_atomic(
        &events_dir.path.join(HEAD_FILE_NAME),
        &CursorState {
            cursor: 42,
            stopped_by_user: false,
        },
    )?;

    register_agy_session(
        &events_dir.path,
        "conv-alpha_1",
        "127.0.0.1:41234",
        "csrf-secret-token",
        Some(app_data_dir.path.as_os_str()),
    )?;

    let sessions_dir = events_dir.path.join(AGY_SESSIONS_DIR_NAME);
    let dir_mode = fs::symlink_metadata(&sessions_dir)?.permissions().mode() & 0o777;
    assert_eq!(dir_mode, 0o700);

    let session_file = sessions_dir.join("conv-alpha_1_41234.json");
    let file_mode = fs::symlink_metadata(&session_file)?.permissions().mode() & 0o777;
    assert_eq!(file_mode, 0o600);

    let expected_cursor_path = app_data_dir
        .path
        .join("brain")
        .join("conv-alpha_1")
        .join(SCRATCH_DIR_NAME)
        .join(AGY_CURSOR_FILE_NAME);
    let parsed: AgySessionRegistration = serde_json::from_str(&fs::read_to_string(&session_file)?)?;
    assert_eq!(
        parsed,
        AgySessionRegistration {
            conversation_id: String::from("conv-alpha_1"),
            ls_address: String::from("127.0.0.1:41234"),
            csrf_token: String::from("csrf-secret-token"),
            cursor_path: expected_cursor_path.clone(),
            is_subagent: false,
        }
    );
    assert_eq!(
        read_cursor_state(&expected_cursor_path),
        Some(CursorState {
            cursor: 42,
            stopped_by_user: false,
        })
    );

    let fallback_id = "conv-fallback-1";
    let fallback_dir = fallback_agy_cursor_dir(&events_dir.path);
    let fallback_cursor = fallback_dir.join(format!("{fallback_id}.json"));
    register_agy_session(
        &events_dir.path,
        fallback_id,
        "[::1]:41235",
        "csrf-ipv6",
        None,
    )?;
    assert_eq!(
        fs::symlink_metadata(&fallback_dir)?.permissions().mode() & 0o777,
        0o700
    );
    let fallback_session_file = sessions_dir.join(format!("{fallback_id}_41235.json"));
    let fallback_reg: AgySessionRegistration =
        serde_json::from_str(&fs::read_to_string(&fallback_session_file)?)?;
    assert_eq!(fallback_reg.cursor_path, fallback_cursor);
    assert_eq!(fallback_reg.ls_address, "[::1]:41235");

    let hook_resolved = resolve_agy_cursor_path(
        &events_dir.path,
        &AgyHookInput {
            hook_event_name: Some(String::from("PreInvocation")),
            conversation_id: Some(String::from(fallback_id)),
            artifact_directory_path: None,
            continuation_active: None,
            termination_reason: None,
        },
    );
    assert_eq!(hook_resolved, Some(fallback_cursor));

    assert_eq!(parse_loopback_ls_address("localhost:5555")?, 5555);
    Ok(())
}

#[test]
fn agy_register_rejects_invalid_inputs_and_symlinked_paths() -> Result<(), NotifyTestError> {
    for bad_addr in [
        "192.168.1.1:8080",
        "example.com:8080",
        "0.0.0.0:8080",
        "169.254.169.254:80",
        "[::2]:8080",
        "127.0.0.1:0",
        "127.0.0.1:08080",
        "127.0.0.1:abc",
        "127.0.0.1:8080/evil",
        "http://127.0.0.1:8080",
        "",
    ] {
        assert!(matches!(
            parse_loopback_ls_address(bad_addr),
            Err(AgyRegisterError::InvalidLsAddress)
        ));
    }
    let overflow_err = parse_loopback_ls_address("127.0.0.1:65536")
        .err()
        .ok_or(NotifyTestError::Assertion("expected port overflow error"))?;
    assert!(matches!(
        overflow_err,
        AgyRegisterError::InvalidLsPort { .. }
    ));
    assert!(overflow_err.source().is_some());

    for bad_id in [
        "",
        "-flag",
        "--help",
        "../escape",
        "a/b",
        ".hidden",
        "id with space",
    ] {
        assert!(matches!(
            validate_conversation_id(bad_id),
            Err(AgyRegisterError::InvalidConversationId)
        ));
    }

    for bad_token in ["", "tok\r\nX-Evil: 1", "tok\n", "tok\0"] {
        assert!(matches!(
            validate_csrf_token(bad_token),
            Err(AgyRegisterError::InvalidCsrfToken)
        ));
    }

    let events_dir = TempDir::new("beamshift-agy-symlink-events")?;
    let outside_dir = TempDir::new("beamshift-agy-symlink-outside")?;
    symlink(
        &outside_dir.path,
        events_dir.path.join(AGY_SESSIONS_DIR_NAME),
    )?;

    let err = register_agy_session(
        &events_dir.path,
        "conv-1",
        "127.0.0.1:41234",
        "secret",
        Some(OsStr::new("/tmp/unused")),
    )
    .err()
    .ok_or(NotifyTestError::Assertion("expected unsafe sessions dir"))?;
    assert!(matches!(err, AgyRegisterError::SessionsDirUnsafe { .. }));
    assert!(err.source().is_some());
    assert!(!outside_dir.path.join("conv-1_41234.json").exists());
    Ok(())
}

#[test]
fn agy_cursor_path_and_lock_file_reject_relative_parent_and_symlinks() -> Result<(), NotifyTestError>
{
    let outside_dir = TempDir::new("beamshift-agy-cursor-outside")?;
    let clean_events = TempDir::new("beamshift-agy-cursor-validate")?;
    let rel_err = register_agy_session(
        &clean_events.path,
        "conv-rel",
        "127.0.0.1:41234",
        "secret",
        Some(OsStr::new("relative/appdata")),
    )
    .err()
    .ok_or(NotifyTestError::Assertion("expected relative cursor error"))?;
    assert!(matches!(
        rel_err,
        AgyRegisterError::InvalidCursorPath {
            source: CursorPathError::NotAbsolute,
            ..
        }
    ));

    let parent_err = register_agy_session(
        &clean_events.path,
        "conv-parent",
        "127.0.0.1:41234",
        "secret",
        Some(OsStr::new("/tmp/a/../b")),
    )
    .err()
    .ok_or(NotifyTestError::Assertion(
        "expected parent-dir cursor error",
    ))?;
    assert!(matches!(
        parent_err,
        AgyRegisterError::InvalidCursorPath {
            source: CursorPathError::ContainsParentDir,
            ..
        }
    ));

    let app_data = TempDir::new("beamshift-agy-cursor-symlink-appdata")?;
    let scratch_dir = app_data
        .path
        .join("brain")
        .join("conv-sym")
        .join(SCRATCH_DIR_NAME);
    fs::create_dir_all(&scratch_dir)?;
    let target_file = outside_dir.path.join("real-target.json");
    fs::write(&target_file, "{\"cursor\":1}\n")?;
    let symlink_cursor = scratch_dir.join(AGY_CURSOR_FILE_NAME);
    symlink(&target_file, &symlink_cursor)?;
    let sym_err = register_agy_session(
        &clean_events.path,
        "conv-sym",
        "127.0.0.1:41234",
        "secret",
        Some(app_data.path.as_os_str()),
    )
    .err()
    .ok_or(NotifyTestError::Assertion("expected symlink cursor error"))?;
    assert!(matches!(
        sym_err,
        AgyRegisterError::InvalidCursorPath {
            source: CursorPathError::Symlink,
            ..
        }
    ));

    let lock_dir = TempDir::new("beamshift-agy-lock-symlink")?;
    let lock_target = outside_dir.path.join("lock-victim");
    fs::write(&lock_target, "untouched")?;
    let guarded_cursor = lock_dir.path.join(AGY_CURSOR_FILE_NAME);
    let symlink_lock = lock_dir.path.join(format!("{AGY_CURSOR_FILE_NAME}.lock"));
    symlink(&lock_target, &symlink_lock)?;
    let lock_err =
        with_cursor_lock(&guarded_cursor, || Ok(()))
            .err()
            .ok_or(NotifyTestError::Assertion(
                "expected symlink lock file rejection",
            ))?;
    assert_eq!(
        lock_err.raw_os_error(),
        Some(nix::errno::Errno::ELOOP as i32)
    );
    assert_eq!(fs::read_to_string(&lock_target)?, "untouched");

    let sessions_dir = clean_events.path.join(AGY_SESSIONS_DIR_NAME);
    let bad_session_file = sessions_dir.join("conv-badcursor_41234.json");
    write_json_atomic_mode(
        &bad_session_file,
        &AgySessionRegistration {
            conversation_id: String::from("conv-badcursor"),
            ls_address: String::from("127.0.0.1:41234"),
            csrf_token: String::from("secret"),
            cursor_path: symlink_cursor,
            is_subagent: false,
        },
        PRIVATE_FILE_MODE,
    )?;
    let report = deliver_to_idle_agy_sessions(&clean_events.path);
    assert!(!report.needs_retry);
    assert!(!bad_session_file.exists());

    Ok(())
}

#[test]
fn agy_hook_user_canceled_sets_stopped_and_pre_invocation_clears_without_events()
-> Result<(), NotifyTestError> {
    let events_dir = TempDir::new("beamshift-agy-cancel-empty-events")?;
    let artifact_dir = TempDir::new("beamshift-agy-cancel-empty-artifact")?;
    let artifact_str = artifact_dir.path.to_string_lossy();
    let cursor_path = artifact_dir
        .path
        .join(SCRATCH_DIR_NAME)
        .join(AGY_CURSOR_FILE_NAME);

    write_json_atomic(
        &events_dir.path.join(HEAD_FILE_NAME),
        &CursorState {
            cursor: 5,
            stopped_by_user: false,
        },
    )?;

    let start_out = run_hook(
        &events_dir.path,
        &format!(
            r#"{{"hookEventName":"SessionStart","conversationId":"conv-cancel","artifactDirectoryPath":"{artifact_str}"}}"#
        ),
    )?;
    assert_eq!(start_out, serde_json::json!({}));

    let cancel_out = run_hook(
        &events_dir.path,
        &format!(
            r#"{{"hookEventName":"Stop","conversationId":"conv-cancel","artifactDirectoryPath":"{artifact_str}","continuationActive":false,"terminationReason":"USER_CANCELED"}}"#
        ),
    )?;
    assert_eq!(cancel_out, serde_json::json!({}));
    assert_eq!(
        read_cursor_state(&cursor_path),
        Some(CursorState {
            cursor: 5,
            stopped_by_user: true,
        })
    );

    let pre_no_events = run_hook(
        &events_dir.path,
        &format!(
            r#"{{"hookEventName":"PreInvocation","conversationId":"conv-cancel","artifactDirectoryPath":"{artifact_str}"}}"#
        ),
    )?;
    assert_eq!(pre_no_events, serde_json::json!({}));
    assert_eq!(
        read_cursor_state(&cursor_path),
        Some(CursorState {
            cursor: 5,
            stopped_by_user: false,
        })
    );
    Ok(())
}

#[test]
fn agy_hook_pre_invocation_clears_stopped_and_delivers_unseen_events() -> Result<(), NotifyTestError>
{
    let events_dir = TempDir::new("beamshift-agy-cancel-events")?;
    let artifact_dir = TempDir::new("beamshift-agy-cancel-artifact")?;
    let artifact_str = artifact_dir.path.to_string_lossy();
    let cursor_path = artifact_dir
        .path
        .join(SCRATCH_DIR_NAME)
        .join(AGY_CURSOR_FILE_NAME);

    write_json_atomic(
        &events_dir.path.join(HEAD_FILE_NAME),
        &CursorState {
            cursor: 5,
            stopped_by_user: false,
        },
    )?;
    let cancel_out = run_hook(
        &events_dir.path,
        &format!(
            r#"{{"hookEventName":"Stop","conversationId":"conv-cancel","artifactDirectoryPath":"{artifact_str}","continuationActive":false,"terminationReason":"USER_CANCELED"}}"#
        ),
    )?;
    assert_eq!(cancel_out, serde_json::json!({}));

    store_batch_atomic(
        &events_dir.path.join(EVENTS_FILE_NAME),
        &sample_batch(6, "User replied after cancel"),
    )?;
    write_json_atomic(
        &events_dir.path.join(HEAD_FILE_NAME),
        &CursorState {
            cursor: 6,
            stopped_by_user: false,
        },
    )?;

    assert_eq!(
        claim_unseen_markdown(&events_dir.path, &cursor_path, StoppedPolicy::Respect)?,
        None
    );
    assert_eq!(
        read_cursor_state(&cursor_path),
        Some(CursorState {
            cursor: 5,
            stopped_by_user: true,
        })
    );

    let pre_with_events = run_hook(
        &events_dir.path,
        &format!(
            r#"{{"hookEventName":"PreInvocation","conversationId":"conv-cancel","artifactDirectoryPath":"{artifact_str}"}}"#
        ),
    )?;
    let msg = pre_with_events
        .get("injectSteps")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|step| step.get("systemMessage"))
        .and_then(|inner| inner.get("systemMessage"))
        .and_then(Value::as_str)
        .ok_or(NotifyTestError::Assertion("missing injected board message"))?;
    assert!(msg.contains("User replied after cancel"));
    assert_eq!(
        read_cursor_state(&cursor_path),
        Some(CursorState {
            cursor: 6,
            stopped_by_user: false,
        })
    );
    Ok(())
}

#[test]
fn rollback_claimed_cursor_restores_previous_and_ignores_newer() -> Result<(), NotifyTestError> {
    let events_dir = TempDir::new("beamshift-agy-rollback-events")?;
    let cursor_dir = TempDir::new("beamshift-agy-rollback-cursor")?;
    let cursor_path = cursor_dir.path.join(AGY_CURSOR_FILE_NAME);

    write_json_atomic(
        &cursor_path,
        &CursorState {
            cursor: 10,
            stopped_by_user: false,
        },
    )?;
    store_batch_atomic(
        &events_dir.path.join(EVENTS_FILE_NAME),
        &sample_batch(11, "Pending batch"),
    )?;
    write_json_atomic(
        &events_dir.path.join(HEAD_FILE_NAME),
        &CursorState {
            cursor: 11,
            stopped_by_user: false,
        },
    )?;

    let claimed = claim_unseen_markdown(&events_dir.path, &cursor_path, StoppedPolicy::Respect)?
        .ok_or(NotifyTestError::Assertion("expected claimed board update"))?;
    assert_eq!(claimed.previous_cursor, 10);
    assert_eq!(claimed.new_cursor, 11);

    rollback_claimed_cursor(&cursor_path, &claimed)?;
    assert_eq!(
        read_cursor_state(&cursor_path),
        Some(CursorState {
            cursor: 10,
            stopped_by_user: false,
        })
    );

    let re_claimed = claim_unseen_markdown(&events_dir.path, &cursor_path, StoppedPolicy::Respect)?
        .ok_or(NotifyTestError::Assertion("expected re-claimed update"))?;
    write_json_atomic(
        &cursor_path,
        &CursorState {
            cursor: 12,
            stopped_by_user: true,
        },
    )?;
    rollback_claimed_cursor(&cursor_path, &re_claimed)?;
    assert_eq!(
        read_cursor_state(&cursor_path),
        Some(CursorState {
            cursor: 12,
            stopped_by_user: true,
        })
    );

    Ok(())
}
