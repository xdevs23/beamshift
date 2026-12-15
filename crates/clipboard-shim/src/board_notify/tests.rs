// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::io::{self, Cursor, Read, Write};
use std::net::TcpListener;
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

use super::agy_hook::{AgyHookInput, resolve_agy_cursor_path};
use super::{
    CursorState, EVENTS_FILE_NAME, HEAD_FILE_NAME, apply_fetched_batch,
    combine_batch_markdown_bounded, derive_board_events_url, fetch_board_events_batch,
    read_all_stored_batches, run_agy_hook_io, store_batch_atomic, write_bounded_batches_atomic,
    write_json_atomic,
};

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
enum NotifyTestError {
    Io(io::Error),
    Json(serde_json::Error),
    Shim(ShimError),
    Assertion(&'static str),
}

impl std::fmt::Display for NotifyTestError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => err.fmt(formatter),
            Self::Json(err) => err.fmt(formatter),
            Self::Shim(err) => err.fmt(formatter),
            Self::Assertion(msg) => formatter.write_str(msg),
        }
    }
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
        &CursorState { cursor: 5 },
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
        &CursorState { cursor: 6 },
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
    let user_md = step
        .get("metadata")
        .and_then(|meta| meta.get("user_markdown"))
        .and_then(Value::as_str)
        .ok_or(NotifyTestError::Assertion("missing metadata.user_markdown"))?;
    assert!(model_msg.contains("User answered request on #34"));
    assert!(user_md.contains("cursor #6"));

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
        &CursorState { cursor: 6 },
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
        &CursorState { cursor: 7 },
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
    assert!(read_all_stored_batches(&events_path).is_empty());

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
fn agy_fallback_cursor_path_is_outside_events_dir() {
    let input = AgyHookInput {
        hook_event_name: Some(String::from("PreInvocation")),
        conversation_id: Some(String::from("conv/1:2")),
        artifact_directory_path: None,
        continuation_active: None,
        termination_reason: None,
    };
    let resolved = resolve_agy_cursor_path(&input);
    assert!(resolved.is_some());
    if let Some(path) = resolved {
        assert!(!path.starts_with(super::DEFAULT_BOARD_EVENTS_DIR));
        assert!(path.to_string_lossy().ends_with("conv_1_2.json"));
    }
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
    let captured = server
        .join()
        .map_err(|_| NotifyTestError::Assertion("mock server thread panicked"))??;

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
