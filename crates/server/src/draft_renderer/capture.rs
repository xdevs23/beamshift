// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde_json::{Value, json};
use tokio::sync::watch;

use super::cdp::CdpClient;
use super::guard::{close_target_and_context, create_isolated_target, spawn_network_guard_loop};
use super::states::{DRAFT_STATES_SCRIPT_ID, extract_states_from_json, merge_state_lists};
use super::types::{
    DraftRenderError, DraftRenderLayout, DraftRenderTheme, RenderedDraftBatch, RenderedDraftImage,
    parse_png_dimensions,
};

const HIDE_DRAFT_CHROME_INIT_SCRIPT: &str = r"(function() {
  const apply = () => {
    const parent = document.head || document.documentElement;
    if (!parent || document.getElementById('__beamshift-draft-capture-style')) return;
    const style = document.createElement('style');
    style.id = '__beamshift-draft-capture-style';
    style.textContent = '[data-draft-chrome] { display: none !important; visibility: hidden !important; } *, *::before, *::after { caret-color: transparent !important; }';
    parent.appendChild(style);
  };
  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', apply, { once: true });
  } else {
    apply();
  }
})();";

pub async fn render_layouts(
    client: &Arc<CdpClient>,
    draft_url: &str,
    allowed_port: u16,
    layouts: &[DraftRenderLayout],
    theme: DraftRenderTheme,
    state: Option<&str>,
    static_states: &[String],
) -> Result<RenderedDraftBatch, DraftRenderError> {
    let mut renders = Vec::with_capacity(layouts.len());
    let mut discovered_states = static_states.to_vec();

    for &layout in layouts {
        let (image, states) = render_single_layout(
            client,
            draft_url,
            allowed_port,
            layout,
            theme,
            state,
            &discovered_states,
        )
        .await?;
        discovered_states = merge_state_lists(discovered_states, states);
        renders.push(image);
    }

    Ok(RenderedDraftBatch {
        renders,
        available_states: discovered_states,
    })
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
    let (load_tx, load_rx) = watch::channel(0_u64);
    let event_task = spawn_network_guard_loop(
        Arc::clone(client),
        events_tx,
        events_rx,
        allowed_port,
        Arc::clone(&child_sessions),
        load_tx,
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
        },
    )
    .await;

    event_task.abort();
    if let Ok(mut set) = child_sessions.lock() {
        for child_sid in set.drain() {
            client.unregister_session(&child_sid);
        }
    }
    client.unregister_session(&session_id);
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
    while *load_rx.borrow_and_update() <= load_before {
        if load_rx.changed().await.is_err() {
            return Err(DraftRenderError::Protocol {
                method: String::from("Page.navigate"),
                detail: String::from("event channel closed before loadEventFired"),
            });
        }
    }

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

    let capture_height =
        wait_ready_and_measure_height(client, params.session_id, viewport_h).await?;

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
                json!({ "source": HIDE_DRAFT_CHROME_INIT_SCRIPT }),
            )
            .await?,
    );
    Ok(())
}

async fn discover_runtime_states(
    client: &CdpClient,
    session_id: &str,
) -> Result<Vec<String>, DraftRenderError> {
    let script_id =
        serde_json::to_string(DRAFT_STATES_SCRIPT_ID).map_err(DraftRenderError::Json)?;
    let expr = format!(
        r"(() => {{
            const out = [];
            const pushFrom = (raw) => {{
                const arr = Array.isArray(raw) ? raw : (raw && Array.isArray(raw.states) ? raw.states : []);
                for (const item of arr) {{
                    if (typeof item === 'string' && item.trim()) out.push(item.trim());
                }}
            }};
            const el = document.getElementById({script_id});
            if (el && el.textContent) {{ try {{ pushFrom(JSON.parse(el.textContent)); }} catch (_) {{}} }}
            const hook = window.__beamshiftDraft;
            if (hook && typeof hook.getStates === 'function') {{ try {{ pushFrom(hook.getStates()); }} catch (_) {{}} }}
            else if (hook && Array.isArray(hook.states)) {{ pushFrom(hook.states); }}
            return out;
        }})()"
    );
    let value = eval_json(client, session_id, &expr).await?;
    Ok(extract_states_from_json(&value))
}

async fn apply_draft_state(
    client: &CdpClient,
    session_id: &str,
    state_name: &str,
) -> Result<(), DraftRenderError> {
    let encoded = serde_json::to_string(state_name).map_err(DraftRenderError::Json)?;
    let expr = format!(
        r"(async () => {{
            const targetState = {encoded};
            const hook = window.__beamshiftDraft;
            if (hook && typeof hook.setState === 'function') {{
                await hook.setState(targetState);
            }} else {{
                document.documentElement.setAttribute('data-draft-state', targetState);
                window.dispatchEvent(new CustomEvent('beamshift:draft-state', {{ detail: {{ state: targetState }} }}));
            }}
            return true;
        }})()"
    );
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
) -> Result<f64, DraftRenderError> {
    let expr = format!(
        r"(async () => {{
            const parent = document.head || document.documentElement;
            if (parent && !document.getElementById('__beamshift-draft-capture-style')) {{
                const style = document.createElement('style');
                style.id = '__beamshift-draft-capture-style';
                style.textContent = '[data-draft-chrome] {{ display: none !important; visibility: hidden !important; }} *, *::before, *::after {{ caret-color: transparent !important; }}';
                parent.appendChild(style);
            }}
            if (document.fonts && document.fonts.ready) await document.fonts.ready;
            await Promise.all(Array.from(document.querySelectorAll('img')).map((img) => img.complete ? Promise.resolve() : new Promise((r) => {{
                img.addEventListener('load', () => r(), {{ once: true }});
                img.addEventListener('error', () => r(), {{ once: true }});
            }})));
            await new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r)));
            const h = Math.max({viewport_h}, document.documentElement ? document.documentElement.scrollHeight : 0, document.body ? document.body.scrollHeight : 0);
            return Math.ceil(h);
        }})()"
    );
    let val = eval_json(client, session_id, &expr).await?;
    let measured = val.as_f64().unwrap_or_else(|| f64::from(viewport_h));
    Ok(measured.max(f64::from(viewport_h)))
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
