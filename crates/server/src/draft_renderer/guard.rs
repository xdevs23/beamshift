// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::error::Error;
use std::sync::{Arc, Mutex};

use axum::http::Uri;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

use super::cdp::{CdpClient, CdpEvent};
use super::types::{AbortOnDrop, DraftRenderError};

#[must_use]
pub fn is_allowed_render_url(raw: &str, allowed_port: u16) -> bool {
    if raw == "about:blank" || raw == "about:srcdoc" || raw.starts_with("data:") {
        return true;
    }
    let candidate = raw.strip_prefix("blob:").unwrap_or(raw);
    let Ok(uri) = candidate.parse::<Uri>() else {
        return false;
    };
    uri.scheme_str() == Some("http")
        && uri.host() == Some("127.0.0.1")
        && uri.port_u16() == Some(allowed_port)
}

pub fn spawn_network_guard_loop(
    client: Arc<CdpClient>,
    events_tx: mpsc::UnboundedSender<CdpEvent>,
    mut events_rx: mpsc::UnboundedReceiver<CdpEvent>,
    allowed_port: u16,
    child_sessions: Arc<Mutex<HashSet<String>>>,
    load_tx: watch::Sender<u64>,
    guard_err_tx: watch::Sender<Option<String>>,
) -> AbortOnDrop {
    let mut disconnect_rx = client.subscribe_disconnect();
    let handle = tokio::spawn(async move {
        loop {
            if disconnect_rx.borrow().is_some() {
                break;
            }
            let ev = tokio::select! {
                biased;
                changed = disconnect_rx.changed() => {
                    if changed.is_err() || disconnect_rx.borrow().is_some() {
                        break;
                    }
                    continue;
                }
                maybe_ev = events_rx.recv() => {
                    let Some(ev) = maybe_ev else {
                        break;
                    };
                    ev
                }
            };
            match ev.method.as_str() {
                "Page.loadEventFired" => {
                    load_tx.send_modify(|seq| *seq = seq.wrapping_add(1));
                }
                "Page.javascriptDialogOpening" => {
                    handle_javascript_dialog(&client, &ev).await;
                }
                "Fetch.requestPaused" => handle_fetch_paused(&client, &ev, allowed_port).await,
                "Target.attachedToTarget" => {
                    handle_attached_child(&client, &events_tx, &child_sessions, &guard_err_tx, &ev)
                        .await;
                }
                "Target.detachedFromTarget" => {
                    if let Some(child_sid) = ev.params.get("sessionId").and_then(Value::as_str) {
                        client.unregister_session(child_sid);
                        if let Ok(mut set) = child_sessions.lock()
                            && !set.remove(child_sid)
                        {
                            tracing::debug!(
                                child_sid,
                                "detached CDP child session was not tracked"
                            );
                        }
                    }
                }
                _ => {}
            }
        }
    });
    AbortOnDrop::new(handle)
}

async fn handle_javascript_dialog(client: &CdpClient, ev: &CdpEvent) {
    if let Err(err) = client
        .call_unit(
            Some(&ev.session_id),
            "Page.handleJavaScriptDialog",
            json!({ "accept": false }),
        )
        .await
    {
        tracing::warn!(
            session_id = ev.session_id.as_str(),
            error = &err as &dyn Error,
            "failed to dismiss JavaScript dialog during draft render"
        );
    }
}

async fn handle_fetch_paused(client: &CdpClient, ev: &CdpEvent, allowed_port: u16) {
    let req_id = ev
        .params
        .get("requestId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let url = ev
        .params
        .get("request")
        .and_then(|req| req.get("url"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let (method, params) = if is_allowed_render_url(url, allowed_port) {
        ("Fetch.continueRequest", json!({ "requestId": req_id }))
    } else {
        (
            "Fetch.failRequest",
            json!({ "requestId": req_id, "errorReason": "BlockedByClient" }),
        )
    };
    drop(client.call_unit(Some(&ev.session_id), method, params).await);
}

async fn handle_attached_child(
    client: &CdpClient,
    events_tx: &mpsc::UnboundedSender<CdpEvent>,
    child_sessions: &Mutex<HashSet<String>>,
    guard_err_tx: &watch::Sender<Option<String>>,
    ev: &CdpEvent,
) {
    let Some(child_sid) = ev.params.get("sessionId").and_then(Value::as_str) else {
        return;
    };
    let child_target_id = ev
        .params
        .get("targetInfo")
        .and_then(|info| info.get("targetId"))
        .and_then(Value::as_str);

    if let Err(err) = client.register_session_sender(child_sid, events_tx.clone()) {
        tracing::warn!(
            child_sid,
            error = &err as &dyn Error,
            "failed to register child CDP session; closing target"
        );
        close_and_detach_child(client, child_sid, child_target_id, child_sessions).await;
        drop(guard_err_tx.send_replace(Some(format!(
            "failed to register child target session {child_sid}: {err}"
        ))));
        return;
    }
    if let Ok(mut set) = child_sessions.lock()
        && !set.insert(child_sid.to_owned())
    {
        tracing::debug!(child_sid, "duplicate CDP child session tracked");
    }

    if let Err(err) = client
        .call_unit(
            Some(child_sid),
            "Fetch.enable",
            json!({ "patterns": [{ "urlPattern": "*", "requestStage": "Request" }] }),
        )
        .await
    {
        tracing::warn!(
            child_sid,
            error = &err as &dyn Error,
            "failed to arm Fetch guard on child target; closing target"
        );
        close_and_detach_child(client, child_sid, child_target_id, child_sessions).await;
        drop(guard_err_tx.send_replace(Some(format!(
            "failed to arm Fetch guard on child target {child_sid}: {err}"
        ))));
        return;
    }

    if ev
        .params
        .get("waitingForDebugger")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        drop(
            client
                .call_unit(
                    Some(child_sid),
                    "Runtime.runIfWaitingForDebugger",
                    json!({}),
                )
                .await,
        );
    }
}

async fn close_and_detach_child(
    client: &CdpClient,
    child_sid: &str,
    child_target_id: Option<&str>,
    child_sessions: &Mutex<HashSet<String>>,
) {
    client.unregister_session(child_sid);
    if let Ok(mut set) = child_sessions.lock()
        && !set.remove(child_sid)
    {
        tracing::debug!(child_sid, "child CDP session was not tracked during close");
    }
    if let Some(target_id) = child_target_id {
        drop(
            client
                .call_unit(None, "Target.closeTarget", json!({ "targetId": target_id }))
                .await,
        );
    }
    drop(
        client
            .call_unit(
                None,
                "Target.detachFromTarget",
                json!({ "sessionId": child_sid }),
            )
            .await,
    );
}

pub async fn create_isolated_target(
    client: &CdpClient,
    viewport_w: u32,
    viewport_h: u32,
) -> Result<(String, String, String), DraftRenderError> {
    let ctx_resp = client
        .call(
            None,
            "Target.createBrowserContext",
            json!({ "disposeOnDetach": true }),
        )
        .await?;
    let browser_context_id = ctx_resp
        .get("browserContextId")
        .and_then(Value::as_str)
        .ok_or_else(|| DraftRenderError::Protocol {
            method: String::from("Target.createBrowserContext"),
            detail: String::from("missing browserContextId"),
        })?
        .to_owned();

    let target_resp = match client
        .call(
            None,
            "Target.createTarget",
            json!({
                "url": "about:blank",
                "browserContextId": browser_context_id,
                "width": viewport_w,
                "height": viewport_h,
            }),
        )
        .await
    {
        Ok(resp) => resp,
        Err(err) => {
            dispose_context(client, &browser_context_id).await;
            return Err(err);
        }
    };
    let Some(target_id) = target_resp.get("targetId").and_then(Value::as_str) else {
        dispose_context(client, &browser_context_id).await;
        return Err(DraftRenderError::Protocol {
            method: String::from("Target.createTarget"),
            detail: String::from("missing targetId"),
        });
    };
    let target_id = target_id.to_owned();

    let attach_resp = match client
        .call(
            None,
            "Target.attachToTarget",
            json!({ "targetId": target_id, "flatten": true }),
        )
        .await
    {
        Ok(resp) => resp,
        Err(err) => {
            close_target_and_context(client, &target_id, &browser_context_id).await;
            return Err(err);
        }
    };
    let Some(session_id) = attach_resp.get("sessionId").and_then(Value::as_str) else {
        close_target_and_context(client, &target_id, &browser_context_id).await;
        return Err(DraftRenderError::Protocol {
            method: String::from("Target.attachToTarget"),
            detail: String::from("missing sessionId"),
        });
    };
    Ok((browser_context_id, target_id, session_id.to_owned()))
}

pub async fn dispose_context(client: &CdpClient, browser_context_id: &str) {
    drop(
        client
            .call_unit(
                None,
                "Target.disposeBrowserContext",
                json!({ "browserContextId": browser_context_id }),
            )
            .await,
    );
}

pub async fn close_target_and_context(
    client: &CdpClient,
    target_id: &str,
    browser_context_id: &str,
) {
    drop(
        client
            .call_unit(None, "Target.closeTarget", json!({ "targetId": target_id }))
            .await,
    );
    dispose_context(client, browser_context_id).await;
}
