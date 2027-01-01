// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use beamshift_contracts::MAX_INLINE_IMAGE_BYTES;
use serde_json::{Value, json};
use tokio::sync::watch;

use super::cdp::CdpClient;
use super::guard::{close_target_and_context, create_isolated_target, spawn_network_guard_loop};
use super::scripts::{
    MOBILE_VIEWPORT_FALLBACK_SCRIPT, WEBRTC_LOCKDOWN_AND_CHROME_SCRIPT, apply_state_js_expression,
    ready_and_measure_js_expression,
};
use super::states::{extract_states_from_json, merge_state_lists, runtime_states_js_expression};
use super::types::{
    DraftRenderError, DraftRenderLayout, DraftRenderTheme, RenderedDraftImage, parse_png_dimensions,
};

pub(super) const MAX_CAPTURE_HEIGHT_PX: u32 = 8_000;

#[must_use]
pub(super) fn clamp_capture_height(measured: f64, viewport_h: u32) -> f64 {
    let min_h = f64::from(viewport_h.min(MAX_CAPTURE_HEIGHT_PX));
    let max_h = f64::from(MAX_CAPTURE_HEIGHT_PX);
    if !measured.is_finite() {
        return min_h;
    }
    measured.ceil().clamp(min_h, max_h)
}

pub(super) struct LayoutRenderOutcome {
    pub(super) image: RenderedDraftImage,
    pub(super) available_states: Vec<String>,
}

pub async fn render_layouts(
    client: &Arc<CdpClient>,
    draft_url: &str,
    allowed_port: u16,
    layouts: &[DraftRenderLayout],
    theme: DraftRenderTheme,
    state: Option<&str>,
    static_states: &[String],
) -> Result<Vec<LayoutRenderOutcome>, DraftRenderError> {
    let mut outcomes = Vec::with_capacity(layouts.len());

    for &layout in layouts {
        let (image, states) = render_single_layout(
            client,
            draft_url,
            allowed_port,
            layout,
            theme,
            state,
            static_states,
        )
        .await?;
        outcomes.push(LayoutRenderOutcome {
            image,
            available_states: states,
        });
    }

    Ok(outcomes)
}

struct SessionUnregisterGuard {
    client: Arc<CdpClient>,
    session_id: String,
    child_sessions: Arc<Mutex<HashSet<String>>>,
}

impl Drop for SessionUnregisterGuard {
    fn drop(&mut self) {
        if let Ok(mut set) = self.child_sessions.lock() {
            for child_sid in set.drain() {
                self.client.unregister_session(&child_sid);
            }
        }
        self.client.unregister_session(&self.session_id);
    }
}

async fn render_single_layout(
    client: &Arc<CdpClient>,
    draft_url: &str,
    allowed_port: u16,
    layout: DraftRenderLayout,
    theme: DraftRenderTheme,
    state: Option<&str>,
    static_states: &[String],
) -> Result<(RenderedDraftImage, Vec<String>), DraftRenderError> {
    let (viewport_w, viewport_h) = layout.viewport();
    let (browser_context_id, target_id, session_id) =
        create_isolated_target(client, viewport_w, viewport_h).await?;

    let (events_tx, events_rx) = match client.register_session(&session_id) {
        Ok(pair) => pair,
        Err(err) => {
            close_target_and_context(client, &target_id, &browser_context_id).await;
            return Err(err);
        }
    };

    let child_sessions = Arc::new(Mutex::new(HashSet::<String>::new()));
    let unregister_guard = SessionUnregisterGuard {
        client: Arc::clone(client),
        session_id: session_id.clone(),
        child_sessions: Arc::clone(&child_sessions),
    };
    let (load_tx, load_rx) = watch::channel(0_u64);
    let (guard_err_tx, guard_err_rx) = watch::channel(None);
    let event_task = spawn_network_guard_loop(
        Arc::clone(client),
        events_tx,
        events_rx,
        allowed_port,
        Arc::clone(&child_sessions),
        load_tx,
        guard_err_tx,
    );

    let outcome = drive_layout_capture(
        client,
        LayoutCaptureParams {
            browser_context_id: &browser_context_id,
            session_id: &session_id,
            draft_url,
            layout,
            theme,
            state,
            static_states,
            load_rx,
            guard_err_rx,
        },
    )
    .await;

    event_task.abort();
    drop(unregister_guard);
    close_target_and_context(client, &target_id, &browser_context_id).await;

    outcome
}

struct LayoutCaptureParams<'a> {
    browser_context_id: &'a str,
    session_id: &'a str,
    draft_url: &'a str,
    layout: DraftRenderLayout,
    theme: DraftRenderTheme,
    state: Option<&'a str>,
    static_states: &'a [String],
    load_rx: watch::Receiver<u64>,
    guard_err_rx: watch::Receiver<Option<String>>,
}

async fn drive_layout_capture(
    client: &CdpClient,
    params: LayoutCaptureParams<'_>,
) -> Result<(RenderedDraftImage, Vec<String>), DraftRenderError> {
    let (viewport_w, viewport_h) = params.layout.viewport();
    configure_capture_session(
        client,
        params.browser_context_id,
        params.session_id,
        params.layout,
        params.theme,
    )
    .await?;

    let mut load_rx = params.load_rx;
    let mut guard_err_rx = params.guard_err_rx;
    let load_before = *load_rx.borrow_and_update();
    let nav_resp = client
        .call(
            Some(params.session_id),
            "Page.navigate",
            json!({ "url": params.draft_url }),
        )
        .await?;
    if let Some(err_text) = nav_resp.get("errorText").and_then(Value::as_str)
        && !err_text.is_empty()
    {
        return Err(DraftRenderError::Protocol {
            method: String::from("Page.navigate"),
            detail: err_text.to_owned(),
        });
    }
    wait_for_load_or_guard_error(&mut load_rx, &mut guard_err_rx, load_before).await?;

    let runtime_states = discover_runtime_states(client, params.session_id).await?;
    let available_states = merge_state_lists(params.static_states.to_vec(), runtime_states);

    if let Some(wanted_state) = params.state {
        if !available_states.iter().any(|item| item == wanted_state) {
            return Err(DraftRenderError::UnknownState {
                requested: wanted_state.to_owned(),
                available: available_states,
            });
        }
        apply_draft_state(client, params.session_id, wanted_state).await?;
    }

    check_guard_error(&guard_err_rx)?;
    let capture_height = wait_ready_and_measure_height(
        client,
        params.session_id,
        viewport_h,
        params.layout.is_mobile(),
    )
    .await?;
    check_guard_error(&guard_err_rx)?;

    let shot = client
        .call(
            Some(params.session_id),
            "Page.captureScreenshot",
            json!({
                "format": "png",
                "captureBeyondViewport": true,
                "clip": {
                    "x": 0.0,
                    "y": 0.0,
                    "width": f64::from(viewport_w),
                    "height": capture_height,
                    "scale": 1.0
                }
            }),
        )
        .await?;
    let b64 = shot
        .get("data")
        .and_then(Value::as_str)
        .ok_or(DraftRenderError::InvalidPng)?;
    let png_bytes = BASE64_STANDARD
        .decode(b64)
        .map_err(|_| DraftRenderError::InvalidPng)?;
    let png_len = u64::try_from(png_bytes.len()).map_err(|_| DraftRenderError::InvalidPng)?;
    if png_len > MAX_INLINE_IMAGE_BYTES {
        return Err(DraftRenderError::ImageOversized {
            layout: params.layout,
            size_bytes: png_len,
        });
    }
    let (width, height) = parse_png_dimensions(&png_bytes).ok_or(DraftRenderError::InvalidPng)?;

    Ok((
        RenderedDraftImage {
            layout: params.layout,
            theme: params.theme,
            state: params.state.map(ToOwned::to_owned),
            width,
            height,
            png_bytes,
        },
        available_states,
    ))
}

fn check_guard_error(
    guard_err_rx: &watch::Receiver<Option<String>>,
) -> Result<(), DraftRenderError> {
    if let Some(detail) = guard_err_rx.borrow().clone() {
        return Err(DraftRenderError::Protocol {
            method: String::from("Target.attachedToTarget"),
            detail,
        });
    }
    Ok(())
}

async fn wait_for_load_or_guard_error(
    load_rx: &mut watch::Receiver<u64>,
    guard_err_rx: &mut watch::Receiver<Option<String>>,
    load_before: u64,
) -> Result<(), DraftRenderError> {
    while *load_rx.borrow_and_update() <= load_before {
        check_guard_error(guard_err_rx)?;
        tokio::select! {
            biased;
            guard_changed = guard_err_rx.changed() => {
                if guard_changed.is_ok() {
                    check_guard_error(guard_err_rx)?;
                }
            }
            load_changed = load_rx.changed() => {
                if load_changed.is_err() {
                    check_guard_error(guard_err_rx)?;
                    return Err(DraftRenderError::Protocol {
                        method: String::from("Page.navigate"),
                        detail: String::from("event channel closed before loadEventFired"),
                    });
                }
            }
        }
    }
    check_guard_error(guard_err_rx)
}

async fn configure_capture_session(
    client: &CdpClient,
    browser_context_id: &str,
    session_id: &str,
    layout: DraftRenderLayout,
    theme: DraftRenderTheme,
) -> Result<(), DraftRenderError> {
    let (viewport_w, viewport_h) = layout.viewport();
    client
        .call_unit(
            None,
            "Browser.setDownloadBehavior",
            json!({ "behavior": "deny", "browserContextId": browser_context_id }),
        )
        .await?;
    for domain in ["Page.enable", "Runtime.enable"] {
        client
            .call_unit(Some(session_id), domain, json!({}))
            .await?;
    }
    client
        .call_unit(
            Some(session_id),
            "Fetch.enable",
            json!({ "patterns": [{ "urlPattern": "*", "requestStage": "Request" }] }),
        )
        .await?;
    client
        .call_unit(
            Some(session_id),
            "Target.setAutoAttach",
            json!({
                "autoAttach": true,
                "waitForDebuggerOnStart": true,
                "flatten": true,
            }),
        )
        .await?;
    client
        .call_unit(
            Some(session_id),
            "Emulation.setDeviceMetricsOverride",
            json!({
                "width": viewport_w,
                "height": viewport_h,
                "deviceScaleFactor": 1.0,
                "mobile": layout.is_mobile(),
            }),
        )
        .await?;
    client
        .call_unit(
            Some(session_id),
            "Emulation.setTimezoneOverride",
            json!({ "timezoneId": "UTC" }),
        )
        .await?;
    client
        .call_unit(
            Some(session_id),
            "Emulation.setLocaleOverride",
            json!({ "locale": "en-US" }),
        )
        .await?;
    client
        .call_unit(
            Some(session_id),
            "Emulation.setEmulatedMedia",
            json!({
                "features": [
                    { "name": "prefers-color-scheme", "value": theme.as_str() },
                    { "name": "prefers-reduced-motion", "value": "reduce" }
                ]
            }),
        )
        .await?;
    drop(
        client
            .call(
                Some(session_id),
                "Page.addScriptToEvaluateOnNewDocument",
                json!({ "source": WEBRTC_LOCKDOWN_AND_CHROME_SCRIPT }),
            )
            .await?,
    );
    if layout.is_mobile() {
        drop(
            client
                .call(
                    Some(session_id),
                    "Page.addScriptToEvaluateOnNewDocument",
                    json!({ "source": MOBILE_VIEWPORT_FALLBACK_SCRIPT }),
                )
                .await?,
        );
    }
    Ok(())
}

async fn discover_runtime_states(
    client: &CdpClient,
    session_id: &str,
) -> Result<Vec<String>, DraftRenderError> {
    let expr = runtime_states_js_expression()?;
    let value = eval_json(client, session_id, &expr).await?;
    Ok(extract_states_from_json(&value))
}

async fn apply_draft_state(
    client: &CdpClient,
    session_id: &str,
    state_name: &str,
) -> Result<(), DraftRenderError> {
    let expr = apply_state_js_expression(state_name)?;
    let resp = client
        .call(
            Some(session_id),
            "Runtime.evaluate",
            json!({ "expression": expr, "awaitPromise": true, "returnByValue": true }),
        )
        .await?;
    if let Some(exc) = resp.get("exceptionDetails") {
        return Err(DraftRenderError::StateScriptFailed {
            state: state_name.to_owned(),
            detail: exc.to_string(),
        });
    }
    Ok(())
}

async fn wait_ready_and_measure_height(
    client: &CdpClient,
    session_id: &str,
    viewport_h: u32,
    is_mobile: bool,
) -> Result<f64, DraftRenderError> {
    let expr = ready_and_measure_js_expression(viewport_h, is_mobile);
    let val = eval_json(client, session_id, &expr).await?;
    let mut measured = val.as_f64().unwrap_or_else(|| f64::from(viewport_h));
    if let Ok(metrics) = client
        .call(Some(session_id), "Page.getLayoutMetrics", json!({}))
        .await
        && let Some(content_h) = metrics
            .get("cssContentSize")
            .or_else(|| metrics.get("contentSize"))
            .and_then(|size| size.get("height"))
            .and_then(Value::as_f64)
        && content_h.is_finite()
    {
        measured = measured.max(content_h);
    }
    Ok(clamp_capture_height(measured, viewport_h))
}

async fn eval_json(
    client: &CdpClient,
    session_id: &str,
    expression: &str,
) -> Result<Value, DraftRenderError> {
    let resp = client
        .call(
            Some(session_id),
            "Runtime.evaluate",
            json!({ "expression": expression, "awaitPromise": true, "returnByValue": true }),
        )
        .await?;
    if let Some(exc) = resp.get("exceptionDetails") {
        return Err(DraftRenderError::Protocol {
            method: String::from("Runtime.evaluate"),
            detail: exc.to_string(),
        });
    }
    Ok(resp
        .get("result")
        .and_then(|res| res.get("value"))
        .cloned()
        .unwrap_or(Value::Null))
}
