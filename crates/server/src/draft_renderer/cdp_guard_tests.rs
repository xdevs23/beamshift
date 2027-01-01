// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::error::Error;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
use tokio::sync::watch;

use super::capture::{MAX_CAPTURE_HEIGHT_PX, clamp_capture_height};
use super::cdp::{CdpClient, PipeFrameDecoder, encode_pipe_frame};
use super::guard::{is_allowed_render_url, spawn_network_guard_loop};
use super::types::DraftRenderError;

async fn read_next_pipe_json<R: AsyncReadExt + Unpin>(
    reader: &mut R,
    decoder: &mut PipeFrameDecoder,
) -> Result<Value, Box<dyn Error>> {
    let mut chunk = [0_u8; 4096];
    loop {
        let read_bytes =
            tokio::time::timeout(Duration::from_secs(2), reader.read(&mut chunk)).await??;
        if read_bytes == 0 {
            return Err("unexpected EOF reading CDP pipe message".into());
        }
        let frames = decoder.push_chunk(&chunk[..read_bytes]);
        if let Some(first) = frames.into_iter().next() {
            return Ok(serde_json::from_slice(&first)?);
        }
    }
}

async fn write_pipe_json<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    value: &Value,
) -> Result<(), Box<dyn Error>> {
    let encoded = serde_json::to_string(value)?;
    writer.write_all(&encode_pipe_frame(&encoded)).await?;
    writer.flush().await?;
    Ok(())
}

#[test]
fn pipe_frame_codec_splits_nul_delimited_and_partial_chunks() -> Result<(), Box<dyn Error>> {
    let first = encode_pipe_frame(r#"{"id":1,"result":{}}"#);
    let second = encode_pipe_frame(r#"{"id":2,"result":{"ok":true}}"#);
    let mut combined = Vec::new();
    combined.extend_from_slice(&first);
    combined.extend_from_slice(&second);

    let mut decoder = PipeFrameDecoder::default();
    let split_at = first.len() + 5;
    let batch1 = decoder.push_chunk(&combined[..split_at]);
    assert_eq!(batch1.len(), 1);
    assert_eq!(
        serde_json::from_slice::<Value>(&batch1[0])?,
        json!({"id": 1, "result": {}})
    );

    let batch2 = decoder.push_chunk(&combined[split_at..]);
    assert_eq!(batch2.len(), 1);
    assert_eq!(
        serde_json::from_slice::<Value>(&batch2[0])?,
        json!({"id": 2, "result": {"ok": true}})
    );
    Ok(())
}

#[tokio::test]
async fn cdp_pipe_eof_immediately_fails_pending_calls_and_unblocks_guard()
-> Result<(), Box<dyn Error>> {
    let (client_write, mut peer_read) = duplex(8192);
    let (peer_write, client_read) = duplex(8192);
    let client = CdpClient::from_transport(client_write, client_read);

    let (events_tx, events_rx) = client.register_session("sid-main")?;
    let child_sessions = Arc::new(Mutex::new(HashSet::new()));
    let (load_tx, mut load_rx) = watch::channel(0_u64);
    let (guard_err_tx, guard_err_rx) = watch::channel(None);
    drop(guard_err_rx);
    let guard_task = spawn_network_guard_loop(
        Arc::clone(&client),
        events_tx,
        events_rx,
        41234,
        child_sessions,
        load_tx,
        guard_err_tx,
    );

    let call_client = Arc::clone(&client);
    let pending_call = tokio::spawn(async move {
        call_client
            .call(None, "Browser.getVersion", json!({}))
            .await
    });

    let mut decoder = PipeFrameDecoder::default();
    let req = read_next_pipe_json(&mut peer_read, &mut decoder).await?;
    assert_eq!(
        req.get("method").and_then(Value::as_str),
        Some("Browser.getVersion")
    );

    drop(peer_write);

    let call_res = tokio::time::timeout(Duration::from_secs(2), pending_call).await??;
    assert!(matches!(
        call_res,
        Err(DraftRenderError::Protocol { method, detail })
            if method == "Browser.getVersion" && detail.contains("EOF")
    ));

    let load_res = tokio::time::timeout(Duration::from_secs(2), load_rx.changed()).await?;
    assert!(load_res.is_err());

    let post_eof_res = client.call(None, "Page.enable", json!({})).await;
    assert!(matches!(
        post_eof_res,
        Err(DraftRenderError::Protocol { method, detail })
            if method == "Page.enable" && detail.contains("EOF")
    ));

    guard_task.abort();
    Ok(())
}

#[tokio::test]
async fn guard_fails_closed_when_child_fetch_enable_errors_and_never_resumes_debugger()
-> Result<(), Box<dyn Error>> {
    let (client_write, mut peer_read) = duplex(16384);
    let (mut peer_write, client_read) = duplex(16384);
    let client = CdpClient::from_transport(client_write, client_read);

    let (events_tx, events_rx) = client.register_session("sid-main")?;
    let child_sessions = Arc::new(Mutex::new(HashSet::new()));
    let (load_tx, load_rx) = watch::channel(0_u64);
    drop(load_rx);
    let (guard_err_tx, mut guard_err_rx) = watch::channel(None);
    let guard_task = spawn_network_guard_loop(
        Arc::clone(&client),
        events_tx,
        events_rx,
        41234,
        child_sessions,
        load_tx,
        guard_err_tx,
    );

    write_pipe_json(
        &mut peer_write,
        &json!({
            "sessionId": "sid-main",
            "method": "Target.attachedToTarget",
            "params": {
                "sessionId": "sid-child",
                "waitingForDebugger": true,
                "targetInfo": { "targetId": "target-child-1", "type": "iframe" }
            }
        }),
    )
    .await?;

    let mut decoder = PipeFrameDecoder::default();
    let mut seen_methods = Vec::new();

    for _ in 0..3 {
        let msg = read_next_pipe_json(&mut peer_read, &mut decoder).await?;
        let id = msg.get("id").and_then(Value::as_u64).ok_or("missing id")?;
        let method = msg
            .get("method")
            .and_then(Value::as_str)
            .ok_or("missing method")?
            .to_owned();
        seen_methods.push(method.clone());

        if method == "Fetch.enable" {
            assert_eq!(
                msg.get("sessionId").and_then(Value::as_str),
                Some("sid-child")
            );
            write_pipe_json(
                &mut peer_write,
                &json!({
                    "id": id,
                    "error": { "code": -32000, "message": "Fetch not allowed on target" }
                }),
            )
            .await?;
        } else {
            write_pipe_json(&mut peer_write, &json!({ "id": id, "result": {} })).await?;
        }
    }

    tokio::time::timeout(Duration::from_secs(2), guard_err_rx.changed()).await??;
    let err_detail = guard_err_rx.borrow().clone();
    assert!(
        err_detail
            .as_deref()
            .is_some_and(|text| text.contains("Fetch guard") && text.contains("sid-child"))
    );
    assert_eq!(
        seen_methods,
        vec![
            "Fetch.enable",
            "Target.closeTarget",
            "Target.detachFromTarget",
        ]
    );
    assert!(
        !seen_methods
            .iter()
            .any(|method| method == "Runtime.runIfWaitingForDebugger")
    );

    guard_task.abort();
    Ok(())
}

#[tokio::test]
async fn guard_auto_dismisses_javascript_dialogs() -> Result<(), Box<dyn Error>> {
    let (client_write, mut peer_read) = duplex(16384);
    let (mut peer_write, client_read) = duplex(16384);
    let client = CdpClient::from_transport(client_write, client_read);

    let (events_tx, events_rx) = client.register_session("sid-main")?;
    let child_sessions = Arc::new(Mutex::new(HashSet::new()));
    let (load_tx, load_rx) = watch::channel(0_u64);
    drop(load_rx);
    let (guard_err_tx, guard_err_rx) = watch::channel(None);
    drop(guard_err_rx);
    let guard_task = spawn_network_guard_loop(
        Arc::clone(&client),
        events_tx,
        events_rx,
        41234,
        child_sessions,
        load_tx,
        guard_err_tx,
    );

    write_pipe_json(
        &mut peer_write,
        &json!({
            "sessionId": "sid-main",
            "method": "Page.javascriptDialogOpening",
            "params": { "message": "blocking alert", "type": "alert" }
        }),
    )
    .await?;

    let mut decoder = PipeFrameDecoder::default();
    let msg = read_next_pipe_json(&mut peer_read, &mut decoder).await?;
    let id = msg.get("id").and_then(Value::as_u64).ok_or("missing id")?;
    assert_eq!(
        msg.get("method").and_then(Value::as_str),
        Some("Page.handleJavaScriptDialog")
    );
    assert_eq!(
        msg.get("sessionId").and_then(Value::as_str),
        Some("sid-main")
    );
    assert_eq!(
        msg.get("params")
            .and_then(|p| p.get("accept"))
            .and_then(Value::as_bool),
        Some(false)
    );
    write_pipe_json(&mut peer_write, &json!({ "id": id, "result": {} })).await?;

    guard_task.abort();
    Ok(())
}

#[test]
fn capture_height_clamp_bounds_adversarial_pages_and_non_finite_values() {
    assert_eq!(
        clamp_capture_height(500.0, 960).to_bits(),
        960.0_f64.to_bits()
    );
    assert_eq!(
        clamp_capture_height(1500.2, 960).to_bits(),
        1501.0_f64.to_bits()
    );
    assert_eq!(
        clamp_capture_height(200_000.0, 844).to_bits(),
        f64::from(MAX_CAPTURE_HEIGHT_PX).to_bits()
    );
    assert_eq!(
        clamp_capture_height(f64::NAN, 844).to_bits(),
        844.0_f64.to_bits()
    );
    assert_eq!(
        clamp_capture_height(f64::INFINITY, 960).to_bits(),
        960.0_f64.to_bits()
    );
}

#[test]
fn render_url_allowlist_blocks_all_non_loopback_and_wrong_port_requests() {
    assert!(is_allowed_render_url("about:blank", 41234));
    assert!(is_allowed_render_url("about:srcdoc", 41234));
    assert!(is_allowed_render_url("data:image/png;base64,AAAA", 41234));
    assert!(is_allowed_render_url(
        "http://127.0.0.1:41234/token/draft.html",
        41234
    ));
    assert!(is_allowed_render_url(
        "blob:http://127.0.0.1:41234/abc",
        41234
    ));

    for blocked in [
        "https://example.com/script.js",
        "http://127.0.0.1:41235/token/draft.html",
        "http://localhost:41234/token/draft.html",
        "https://127.0.0.1:41234/token/draft.html",
        "file:///etc/passwd",
        "ws://127.0.0.1:41234/ws",
        "blob:https://example.com/abc",
    ] {
        assert!(
            !is_allowed_render_url(blocked, 41234),
            "should block {blocked}"
        );
    }
}
