// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use url::Url;

use crate::env::{LauncherEnv, ensure_private_dir};
use crate::error::{HarnessError, HarnessResult};
use crate::receipt::{
    FIXED_CLOCK_PAUSE_MS, FRAME_INTERVAL_MS, ReadinessRecord, ScrollPositionRecord, VariantConfig,
};
use crate::server::BoundaryHandle;

pub const SHIPPED_FONTS: &[(&str, &[u16])] = &[
    ("Figtree", &[400, 500, 600, 700]),
    ("Mona Sans", &[400, 500, 600, 700]),
    ("IosevkaTerm Nerd Font Mono", &[400, 500, 600, 700]),
];

static PROFILE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
struct CdpEvent {
    session_id: String,
    method: String,
    params: Value,
}

struct CdpClient {
    next_id: AtomicU64,
    tx: mpsc::UnboundedSender<String>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<HarnessResult<Value>>>>>,
    sessions: Arc<Mutex<HashMap<String, mpsc::UnboundedSender<CdpEvent>>>>,
    io_task: JoinHandle<()>,
}

impl CdpClient {
    async fn connect(ws_url: &str) -> HarnessResult<Arc<Self>> {
        let (ws_stream, handshake_resp) = connect_async(ws_url)
            .await
            .map_err(|err| HarnessError::ws("connect to Chromium DevTools", err))?;
        if handshake_resp.status().as_u16() != 101 {
            return Err(HarnessError::cdp(
                "connect",
                format!(
                    "unexpected DevTools WebSocket handshake status {}",
                    handshake_resp.status()
                ),
            ));
        }
        let (mut sink, mut stream) = ws_stream.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<HarnessResult<Value>>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let sessions: Arc<Mutex<HashMap<String, mpsc::UnboundedSender<CdpEvent>>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let pending_reader = Arc::clone(&pending);
        let sessions_reader = Arc::clone(&sessions);

        let io_task = tokio::spawn(async move {
            let writer = tokio::spawn(async move {
                while let Some(msg) = rx.recv().await {
                    if sink.send(WsMessage::Text(msg.into())).await.is_err() {
                        break;
                    }
                }
            });

            while let Some(frame) = stream.next().await {
                let Ok(WsMessage::Text(text)) = frame else {
                    if matches!(frame, Ok(WsMessage::Close(_)) | Err(_)) {
                        break;
                    }
                    continue;
                };
                let Ok(val) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if let Some(id) = val.get("id").and_then(Value::as_u64) {
                    let responder = pending_reader
                        .lock()
                        .ok()
                        .and_then(|mut map| map.remove(&id));
                    if let Some(tx_resp) = responder {
                        let outcome = if let Some(err) = val.get("error") {
                            Err(HarnessError::cdp("protocol error", err.to_string()))
                        } else {
                            Ok(val.get("result").cloned().unwrap_or(Value::Null))
                        };
                        if tx_resp.send(outcome).is_err() {
                            eprintln!("CDP response receiver dropped for request id {id}");
                        }
                    }
                } else if let Some(method) = val.get("method").and_then(Value::as_str) {
                    let params = val.get("params").cloned().unwrap_or(Value::Null);
                    if let Some(sid) = val.get("sessionId").and_then(Value::as_str) {
                        let sender = sessions_reader
                            .lock()
                            .ok()
                            .and_then(|map| map.get(sid).cloned());
                        if let Some(s) = sender
                            && s.send(CdpEvent {
                                session_id: sid.to_owned(),
                                method: method.to_owned(),
                                params,
                            })
                            .is_err()
                            && let Ok(mut map) = sessions_reader.lock()
                        {
                            let removed = map.remove(sid);
                            if removed.is_none() {
                                eprintln!("CDP session {sid} already unregistered");
                            }
                        }
                    }
                }
            }
            writer.abort();
        });

        Ok(Arc::new(Self {
            next_id: AtomicU64::new(1),
            tx,
            pending,
            sessions,
            io_task,
        }))
    }

    async fn call(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
    ) -> HarnessResult<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut msg = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        if let Some(sid) = session_id
            && let Some(obj) = msg.as_object_mut()
            && obj
                .insert(String::from("sessionId"), Value::String(sid.to_owned()))
                .is_some()
        {
            return Err(HarnessError::cdp(method, "duplicate sessionId field"));
        }
        let encoded = serde_json::to_string(&msg)
            .map_err(|err| HarnessError::json("serialize CDP request", err))?;

        let (resp_tx, resp_rx) = oneshot::channel();
        {
            let mut guard = self
                .pending
                .lock()
                .map_err(|_| HarnessError::poisoned("CDP pending map mutex poisoned"))?;
            if guard.insert(id, resp_tx).is_some() {
                return Err(HarnessError::cdp(method, "duplicate CDP request id"));
            }
        }

        if self.tx.send(encoded).is_err() {
            if let Ok(mut guard) = self.pending.lock() {
                let removed = guard.remove(&id);
                if removed.is_none() {
                    eprintln!("CDP pending request {id} already removed on send failure");
                }
            }
            return Err(HarnessError::cdp(method, "CDP channel closed"));
        }

        match tokio::time::timeout(Duration::from_secs(30), resp_rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(HarnessError::cdp(method, "CDP responder dropped")),
            Err(_) => {
                if let Ok(mut guard) = self.pending.lock() {
                    let removed = guard.remove(&id);
                    if removed.is_none() {
                        eprintln!("CDP pending request {id} already removed on timeout");
                    }
                }
                Err(HarnessError::cdp(method, "timed out after 30s"))
            }
        }
    }

    async fn call_unit(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
    ) -> HarnessResult<()> {
        let val = self.call(session_id, method, params).await?;
        if val.is_object() || val.is_null() {
            Ok(())
        } else {
            Err(HarnessError::cdp(
                method,
                format!("unexpected non-object CDP result: {val}"),
            ))
        }
    }

    fn register_session(
        &self,
        session_id: &str,
    ) -> HarnessResult<(
        mpsc::UnboundedSender<CdpEvent>,
        mpsc::UnboundedReceiver<CdpEvent>,
    )> {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut guard = self
            .sessions
            .lock()
            .map_err(|_| HarnessError::poisoned("CDP sessions map mutex poisoned"))?;
        if guard.insert(session_id.to_owned(), tx.clone()).is_some() {
            return Err(HarnessError::cdp(
                "register_session",
                format!("duplicate session id {session_id}"),
            ));
        }
        Ok((tx, rx))
    }

    fn register_session_sender(
        &self,
        session_id: &str,
        tx: mpsc::UnboundedSender<CdpEvent>,
    ) -> HarnessResult<()> {
        let mut guard = self
            .sessions
            .lock()
            .map_err(|_| HarnessError::poisoned("CDP sessions map mutex poisoned"))?;
        if guard.insert(session_id.to_owned(), tx).is_some() {
            return Err(HarnessError::cdp(
                "register_session_sender",
                format!("duplicate child session id {session_id}"),
            ));
        }
        Ok(())
    }

    fn unregister_session(&self, session_id: &str) {
        if let Ok(mut guard) = self.sessions.lock() {
            let removed = guard.remove(session_id);
            if removed.is_none() {
                eprintln!("CDP session {session_id} was not registered at unregister");
            }
        }
    }
}

pub struct ChromiumProcess {
    child: Mutex<Option<Child>>,
    pid: Option<u32>,
    client: Arc<CdpClient>,
    pub browser_version: String,
    stderr_task: JoinHandle<()>,
}

fn spawn_chromium_child(env: &LauncherEnv, profile_dir: &std::path::Path) -> HarnessResult<Child> {
    Command::new(&env.chromium_bin)
        .arg("--headless=new")
        .arg("--no-sandbox")
        .arg("--disable-gpu")
        .arg("--disable-gpu-compositing")
        .arg("--disable-partial-raster")
        .arg("--disable-skia-runtime-opts")
        .arg("--num-raster-threads=1")
        .arg("--disable-dev-shm-usage")
        .arg("--disable-background-networking")
        .arg("--disable-component-update")
        .arg("--disable-extensions")
        .arg("--disable-sync")
        .arg("--metrics-recording-only")
        .arg("--no-first-run")
        .arg("--mute-audio")
        .arg("--lang=en-US")
        .arg("--force-device-scale-factor=1")
        .arg("--font-render-hinting=none")
        .arg("--js-flags=--wasm-compact-imports")
        .arg("--proxy-server=direct://")
        .arg("--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1")
        .arg("--remote-debugging-port=0")
        .arg(format!("--user-data-dir={}", profile_dir.display()))
        .env("FONTCONFIG_FILE", &env.fontconfig_file)
        .env("HOME", &env.home_dir)
        .env("XDG_CACHE_HOME", &env.xdg_cache_home)
        .env("XDG_CONFIG_HOME", &env.xdg_config_home)
        .env("XDG_DATA_HOME", &env.xdg_data_home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|err| HarnessError::io("spawn locked Chromium", err))
}

impl ChromiumProcess {
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    pub async fn launch(env: &LauncherEnv) -> HarnessResult<Self> {
        let idx = PROFILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let profile_dir = env.scratch_dir.join(format!("p{idx}"));
        ensure_private_dir(&profile_dir)?;

        let mut child = spawn_chromium_child(env, &profile_dir)?;
        let pid = child.id();

        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| HarnessError::cdp("launch", "missing Chromium stderr pipe"))?;

        let mut lines = BufReader::new(stderr).lines();
        let ws_url_res = tokio::time::timeout(Duration::from_secs(20), async {
            let mut captured = Vec::new();
            while let Some(line) = lines
                .next_line()
                .await
                .map_err(|err| HarnessError::io("read Chromium stderr", err))?
            {
                if let Some(pos) = line.find("DevTools listening on ") {
                    let url = line[pos + "DevTools listening on ".len()..].trim();
                    return Ok(url.to_owned());
                }
                if captured.len() < 30 {
                    captured.push(line);
                }
            }
            Err(HarnessError::cdp(
                "launch",
                format!(
                    "Chromium exited before reporting DevTools URL: {}",
                    captured.join(" | ")
                ),
            ))
        })
        .await;

        let ws_url = match ws_url_res {
            Ok(Ok(url)) => url,
            Ok(Err(err)) => {
                kill_and_reap(&mut child).await;
                return Err(err);
            }
            Err(_) => {
                kill_and_reap(&mut child).await;
                return Err(HarnessError::cdp(
                    "launch",
                    "timed out waiting for Chromium DevTools URL",
                ));
            }
        };

        let stderr_task =
            tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });

        let client = match CdpClient::connect(&ws_url).await {
            Ok(c) => c,
            Err(err) => {
                stderr_task.abort();
                kill_and_reap(&mut child).await;
                return Err(err);
            }
        };
        let version_info = match client.call(None, "Browser.getVersion", json!({})).await {
            Ok(info) => info,
            Err(err) => {
                stderr_task.abort();
                client.io_task.abort();
                kill_and_reap(&mut child).await;
                return Err(err);
            }
        };
        let browser_version = version_info
            .get("product")
            .and_then(Value::as_str)
            .ok_or_else(|| HarnessError::cdp("Browser.getVersion", "missing product string"))?
            .to_owned();

        Ok(Self {
            child: Mutex::new(Some(child)),
            pid,
            client,
            browser_version,
            stderr_task,
        })
    }

    async fn create_isolated_target(
        &self,
        width: u32,
        height: u32,
    ) -> HarnessResult<(String, String, String)> {
        let ctx_resp = self
            .client
            .call(
                None,
                "Target.createBrowserContext",
                json!({ "disposeOnDetach": true }),
            )
            .await?;
        let browser_context_id = ctx_resp
            .get("browserContextId")
            .and_then(Value::as_str)
            .ok_or_else(|| HarnessError::cdp("createBrowserContext", "missing browserContextId"))?
            .to_owned();

        let target_resp = match self
            .client
            .call(
                None,
                "Target.createTarget",
                json!({
                    "url": "about:blank",
                    "browserContextId": browser_context_id,
                    "width": width,
                    "height": height,
                }),
            )
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                dispose_context_best_effort(&self.client, &browser_context_id).await;
                return Err(err);
            }
        };
        let target_id = if let Some(tid) = target_resp.get("targetId").and_then(Value::as_str) {
            tid.to_owned()
        } else {
            dispose_context_best_effort(&self.client, &browser_context_id).await;
            return Err(HarnessError::cdp("createTarget", "missing targetId"));
        };

        let attach_resp = match self
            .client
            .call(
                None,
                "Target.attachToTarget",
                json!({
                    "targetId": target_id,
                    "flatten": true,
                }),
            )
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                close_target_and_context(&self.client, &target_id, &browser_context_id).await;
                return Err(err);
            }
        };
        let session_id = if let Some(sid) = attach_resp.get("sessionId").and_then(Value::as_str) {
            sid.to_owned()
        } else {
            close_target_and_context(&self.client, &target_id, &browser_context_id).await;
            return Err(HarnessError::cdp("attachToTarget", "missing sessionId"));
        };

        Ok((browser_context_id, target_id, session_id))
    }

    async fn configure_variant_session(
        &self,
        browser_context_id: &str,
        session_id: &str,
        variant: &VariantConfig,
    ) -> HarnessResult<()> {
        self.client
            .call_unit(
                None,
                "Browser.setDownloadBehavior",
                json!({ "behavior": "deny", "browserContextId": browser_context_id }),
            )
            .await?;
        for domain in [
            "Page.enable",
            "Runtime.enable",
            "Network.enable",
            "DOM.enable",
        ] {
            self.client
                .call_unit(Some(session_id), domain, json!({}))
                .await?;
        }
        self.client
            .call_unit(
                Some(session_id),
                "Emulation.setDeviceMetricsOverride",
                json!({
                    "width": variant.width,
                    "height": variant.height,
                    "deviceScaleFactor": 1.0,
                    "mobile": variant.width < 600,
                }),
            )
            .await?;
        self.client
            .call_unit(
                Some(session_id),
                "Emulation.setTimezoneOverride",
                json!({ "timezoneId": "UTC" }),
            )
            .await?;
        self.client
            .call_unit(
                Some(session_id),
                "Emulation.setLocaleOverride",
                json!({ "locale": variant.locale }),
            )
            .await?;
        self.client
            .call_unit(
                Some(session_id),
                "Emulation.setEmulatedMedia",
                json!({
                    "features": [
                        { "name": "prefers-color-scheme", "value": variant.theme.as_str() },
                        { "name": "prefers-reduced-motion", "value": "reduce" }
                    ]
                }),
            )
            .await?;
        self.client
            .call_unit(
                Some(session_id),
                "Fetch.enable",
                json!({
                    "patterns": [{ "urlPattern": "*", "requestStage": "Request" }]
                }),
            )
            .await?;
        self.client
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
        let init_script = build_init_script(variant.theme.as_str(), FIXED_CLOCK_PAUSE_MS);
        let add_res = self
            .client
            .call(
                Some(session_id),
                "Page.addScriptToEvaluateOnNewDocument",
                json!({ "source": init_script }),
            )
            .await?;
        if add_res.get("identifier").and_then(Value::as_str).is_none() {
            return Err(HarnessError::cdp(
                "Page.addScriptToEvaluateOnNewDocument",
                "missing script identifier",
            ));
        }
        Ok(())
    }

    pub async fn open_page(
        &self,
        variant: &VariantConfig,
        allowed_origin: &str,
        boundary: BoundaryHandle,
    ) -> HarnessResult<PageSession> {
        let parsed_allowed = Url::parse(allowed_origin).map_err(|err| {
            HarnessError::cdp(
                "open_page",
                format!("invalid allowed origin {allowed_origin:?}: {err}"),
            )
        })?;
        let (browser_context_id, target_id, session_id) = self
            .create_isolated_target(variant.width, variant.height)
            .await?;
        let (events_tx, events_rx) = match self.client.register_session(&session_id) {
            Ok(pair) => pair,
            Err(err) => {
                close_target_and_context(&self.client, &target_id, &browser_context_id).await;
                return Err(err);
            }
        };
        if let Err(err) = self
            .configure_variant_session(&browser_context_id, &session_id, variant)
            .await
        {
            self.client.unregister_session(&session_id);
            close_target_and_context(&self.client, &target_id, &browser_context_id).await;
            return Err(err);
        }

        let closing = Arc::new(AtomicBool::new(false));
        let child_sessions = Arc::new(Mutex::new(HashSet::<String>::new()));
        let (load_tx, load_rx) = watch::channel(0_u64);
        let event_task = spawn_session_event_loop(
            SessionEventLoopArgs {
                client: Arc::clone(&self.client),
                events_tx,
                allowed_origin: parsed_allowed,
                allowed_origin_str: allowed_origin.to_owned(),
                boundary,
                closing: Arc::clone(&closing),
                child_sessions: Arc::clone(&child_sessions),
                load_tx,
            },
            events_rx,
        );

        Ok(PageSession {
            client: Arc::clone(&self.client),
            browser_context_id,
            target_id,
            session_id,
            closing,
            child_sessions,
            load_rx,
            event_task,
        })
    }

    pub async fn render_html_full_page(&self, html: &str, width: u32) -> HarnessResult<Vec<u8>> {
        let (browser_context_id, target_id, session_id) =
            self.create_isolated_target(width, 900).await?;
        let (events_tx, events_rx) = match self.client.register_session(&session_id) {
            Ok(pair) => pair,
            Err(err) => {
                close_target_and_context(&self.client, &target_id, &browser_context_id).await;
                return Err(err);
            }
        };

        let blocker_closing = Arc::new(AtomicBool::new(false));
        let blocker_child_sessions = Arc::new(Mutex::new(HashSet::<String>::new()));
        let blocker_task = spawn_sheet_blocker_loop(
            Arc::clone(&self.client),
            events_tx,
            events_rx,
            Arc::clone(&blocker_closing),
            Arc::clone(&blocker_child_sessions),
        );

        let outcome = self
            .capture_sheet_document(&browser_context_id, &session_id, html, width)
            .await;

        blocker_closing.store(true, Ordering::Relaxed);
        blocker_task.abort();
        unregister_all_children(&self.client, &blocker_child_sessions);
        self.client.unregister_session(&session_id);
        close_target_and_context(&self.client, &target_id, &browser_context_id).await;

        outcome
    }

    async fn configure_sheet_session(
        &self,
        browser_context_id: &str,
        session_id: &str,
        width: u32,
    ) -> HarnessResult<()> {
        self.client
            .call_unit(
                None,
                "Browser.setDownloadBehavior",
                json!({ "behavior": "deny", "browserContextId": browser_context_id }),
            )
            .await?;
        self.client
            .call_unit(Some(session_id), "Page.enable", json!({}))
            .await?;
        self.client
            .call_unit(Some(session_id), "Runtime.enable", json!({}))
            .await?;
        self.client
            .call_unit(
                Some(session_id),
                "Fetch.enable",
                json!({ "patterns": [{ "urlPattern": "*", "requestStage": "Request" }] }),
            )
            .await?;
        self.client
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
        self.client
            .call_unit(
                Some(session_id),
                "Emulation.setDeviceMetricsOverride",
                json!({
                    "width": width,
                    "height": 900,
                    "deviceScaleFactor": 1.0,
                    "mobile": false,
                }),
            )
            .await
    }

    async fn capture_sheet_document(
        &self,
        browser_context_id: &str,
        session_id: &str,
        html: &str,
        width: u32,
    ) -> HarnessResult<Vec<u8>> {
        self.configure_sheet_session(browser_context_id, session_id, width)
            .await?;

        let frame_tree = self
            .client
            .call(Some(session_id), "Page.getFrameTree", json!({}))
            .await?;
        let frame_id = frame_tree
            .get("frameTree")
            .and_then(|ft| ft.get("frame"))
            .and_then(|f| f.get("id"))
            .and_then(Value::as_str)
            .ok_or_else(|| HarnessError::cdp("getFrameTree", "missing root frame id"))?
            .to_owned();

        self.client
            .call_unit(
                Some(session_id),
                "Page.setDocumentContent",
                json!({ "frameId": frame_id, "html": html }),
            )
            .await?;

        let ready_eval = self
            .client
            .call(
                Some(session_id),
                "Runtime.evaluate",
                json!({
                    "expression": r"(async () => {
                        await document.fonts.ready;
                        const imgs = Array.from(document.querySelectorAll('img'));
                        await Promise.all(imgs.map(img => {
                            if (img.complete && img.naturalWidth > 0) return Promise.resolve();
                            return new Promise((resolve) => {
                                const done = () => resolve();
                                img.addEventListener('load', done, { once: true });
                                img.addEventListener('error', done, { once: true });
                                if (img.decode) img.decode().then(done, done);
                            });
                        }));
                        return Math.max(document.documentElement.scrollHeight, document.body.scrollHeight, 100);
                    })()",
                    "awaitPromise": true,
                    "returnByValue": true,
                }),
            )
            .await?;
        if let Some(exc) = ready_eval.get("exceptionDetails") {
            return Err(HarnessError::cdp(
                "render_html_full_page ready",
                exc.to_string(),
            ));
        }
        let height_f64 = ready_eval
            .get("result")
            .and_then(|r| r.get("value"))
            .and_then(Value::as_f64)
            .ok_or_else(|| {
                HarnessError::cdp("render_html_full_page", "missing measured document height")
            })?;

        let shot = self
            .client
            .call(
                Some(session_id),
                "Page.captureScreenshot",
                json!({
                    "format": "png",
                    "captureBeyondViewport": true,
                    "clip": {
                        "x": 0.0,
                        "y": 0.0,
                        "width": f64::from(width),
                        "height": height_f64.ceil(),
                        "scale": 1.0
                    }
                }),
            )
            .await?;

        let b64 = shot
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| HarnessError::cdp("captureScreenshot", "missing base64 PNG data"))?;
        STANDARD
            .decode(b64)
            .map_err(|err| HarnessError::cdp("captureScreenshot", format!("invalid base64: {err}")))
    }

    pub async fn shutdown(self) {
        if let Err(err) = tokio::time::timeout(
            Duration::from_secs(3),
            self.client.call_unit(None, "Browser.close", json!({})),
        )
        .await
        {
            eprintln!("CDP Browser.close timed out: {err}");
        }

        let child_opt = self.child.lock().ok().and_then(|mut g| g.take());
        if let Some(mut child) = child_opt {
            match tokio::time::timeout(Duration::from_secs(3), child.wait()).await {
                Ok(Ok(status)) => {
                    if !status.success() {
                        eprintln!("Chromium exited after Browser.close with status {status}");
                    }
                }
                Ok(Err(err)) => {
                    eprintln!("Chromium wait error after Browser.close: {err}");
                    kill_and_reap(&mut child).await;
                }
                Err(_) => {
                    kill_and_reap(&mut child).await;
                }
            }
        }
        self.stderr_task.abort();
        self.client.io_task.abort();
    }
}

fn spawn_sheet_blocker_loop(
    client: Arc<CdpClient>,
    events_tx: mpsc::UnboundedSender<CdpEvent>,
    mut events_rx: mpsc::UnboundedReceiver<CdpEvent>,
    closing: Arc<AtomicBool>,
    child_sessions: Arc<Mutex<HashSet<String>>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(ev) = events_rx.recv().await {
            match ev.method.as_str() {
                "Fetch.requestPaused" => {
                    let req_id = ev
                        .params
                        .get("requestId")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let url = ev
                        .params
                        .get("request")
                        .and_then(|r| r.get("url"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let allowed_local = url.starts_with("about:") || url.starts_with("data:");
                    let res = if allowed_local {
                        client
                            .call_unit(
                                Some(&ev.session_id),
                                "Fetch.continueRequest",
                                json!({ "requestId": req_id }),
                            )
                            .await
                    } else {
                        client
                            .call_unit(
                                Some(&ev.session_id),
                                "Fetch.failRequest",
                                json!({ "requestId": req_id, "errorReason": "BlockedByClient" }),
                            )
                            .await
                    };
                    if let Err(err) = res
                        && !closing.load(Ordering::Relaxed)
                    {
                        eprintln!("sheet Fetch handler error for {url}: {err}");
                    }
                }
                "Target.attachedToTarget" => {
                    if let Some(child_sid) = ev.params.get("sessionId").and_then(Value::as_str) {
                        if client
                            .register_session_sender(child_sid, events_tx.clone())
                            .is_ok()
                            && let Ok(mut set) = child_sessions.lock()
                        {
                            let inserted = set.insert(child_sid.to_owned());
                            if !inserted {
                                eprintln!("duplicate sheet child session {child_sid}");
                            }
                        }
                        if let Err(err) = client
                            .call_unit(
                                Some(child_sid),
                                "Fetch.enable",
                                json!({ "patterns": [{ "urlPattern": "*", "requestStage": "Request" }] }),
                            )
                            .await
                        {
                            eprintln!("sheet child Fetch.enable failed: {err}");
                        }
                        if ev
                            .params
                            .get("waitingForDebugger")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                            && let Err(err) = client
                                .call_unit(
                                    Some(child_sid),
                                    "Runtime.runIfWaitingForDebugger",
                                    json!({}),
                                )
                                .await
                        {
                            eprintln!("sheet child runIfWaitingForDebugger failed: {err}");
                        }
                    }
                }
                _ => {}
            }
        }
    })
}

async fn kill_and_reap(child: &mut Child) {
    if let Err(err) = child.kill().await
        && err.kind() != std::io::ErrorKind::InvalidInput
    {
        eprintln!("failed to kill Chromium child: {err}");
    }
    if let Err(err) = child.wait().await {
        eprintln!("failed to wait on Chromium child: {err}");
    }
}

async fn dispose_context_best_effort(client: &CdpClient, browser_context_id: &str) {
    if let Err(err) = client
        .call_unit(
            None,
            "Target.disposeBrowserContext",
            json!({ "browserContextId": browser_context_id }),
        )
        .await
    {
        eprintln!("Target.disposeBrowserContext warning: {err}");
    }
}

async fn close_target_and_context(client: &CdpClient, target_id: &str, browser_context_id: &str) {
    if let Err(err) = client
        .call_unit(None, "Target.closeTarget", json!({ "targetId": target_id }))
        .await
    {
        eprintln!("Target.closeTarget warning: {err}");
    }
    dispose_context_best_effort(client, browser_context_id).await;
}

fn unregister_all_children(client: &CdpClient, children: &Mutex<HashSet<String>>) {
    if let Ok(mut set) = children.lock() {
        for sid in set.drain() {
            client.unregister_session(&sid);
        }
    }
}

pub struct PageSession {
    client: Arc<CdpClient>,
    browser_context_id: String,
    target_id: String,
    session_id: String,
    closing: Arc<AtomicBool>,
    child_sessions: Arc<Mutex<HashSet<String>>>,
    load_rx: watch::Receiver<u64>,
    event_task: JoinHandle<()>,
}

impl PageSession {
    pub async fn navigate(&self, url: &str) -> HarnessResult<()> {
        let resp = self
            .client
            .call(
                Some(&self.session_id),
                "Page.navigate",
                json!({ "url": url }),
            )
            .await?;
        if let Some(err_text) = resp.get("errorText").and_then(Value::as_str)
            && !err_text.is_empty()
        {
            return Err(HarnessError::cdp(
                "Page.navigate",
                format!("{url}: {err_text}"),
            ));
        }
        Ok(())
    }

    pub async fn reload(&self) -> HarnessResult<()> {
        let mut rx = self.load_rx.clone();
        let before = *rx.borrow_and_update();
        self.client
            .call_unit(
                Some(&self.session_id),
                "Page.reload",
                json!({ "ignoreCache": false }),
            )
            .await?;
        let waited = tokio::time::timeout(Duration::from_secs(15), async {
            while *rx.borrow_and_update() <= before {
                if rx.changed().await.is_err() {
                    break;
                }
            }
        })
        .await;
        if waited.is_err() || *rx.borrow() <= before {
            return Err(HarnessError::cdp(
                "Page.reload",
                "timed out waiting for Page.loadEventFired after reload",
            ));
        }
        Ok(())
    }

    pub async fn wheel_at(&self, x: f64, y: f64, delta_x: f64, delta_y: f64) -> HarnessResult<()> {
        self.client
            .call_unit(
                Some(&self.session_id),
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mouseWheel",
                    "x": x,
                    "y": y,
                    "deltaX": delta_x,
                    "deltaY": delta_y,
                }),
            )
            .await?;
        self.wait_next_real_frame().await?;
        Ok(())
    }

    pub async fn touch_start(&self, x: f64, y: f64) -> HarnessResult<()> {
        self.dispatch_touch("touchStart", json!([{ "x": x, "y": y }]))
            .await
    }

    pub async fn touch_move(&self, x: f64, y: f64) -> HarnessResult<()> {
        self.dispatch_touch("touchMove", json!([{ "x": x, "y": y }]))
            .await
    }

    pub async fn touch_end(&self) -> HarnessResult<()> {
        self.dispatch_touch("touchEnd", json!([])).await
    }

    async fn dispatch_touch(&self, event_type: &str, points: Value) -> HarnessResult<()> {
        self.client
            .call_unit(
                Some(&self.session_id),
                "Input.dispatchTouchEvent",
                json!({ "type": event_type, "touchPoints": points }),
            )
            .await?;
        self.wait_next_real_frame().await?;
        Ok(())
    }

    pub async fn eval_json(&self, expression: &str) -> HarnessResult<Value> {
        let resp = self
            .client
            .call(
                Some(&self.session_id),
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "awaitPromise": true,
                    "returnByValue": true,
                }),
            )
            .await?;
        if let Some(exc) = resp.get("exceptionDetails") {
            return Err(HarnessError::cdp("Runtime.evaluate", exc.to_string()));
        }
        Ok(resp
            .get("result")
            .and_then(|r| r.get("value"))
            .cloned()
            .unwrap_or(Value::Null))
    }

    pub async fn advance_frames(&self, count: u32) -> HarnessResult<u64> {
        let mut last_elapsed = 0_u64;
        for _ in 0..count {
            let expr =
                format!("window.__vhClock ? window.__vhClock.advance({FRAME_INTERVAL_MS}) : 0");
            let val = self.eval_json(&expr).await?;
            last_elapsed = val.as_u64().unwrap_or(last_elapsed);
        }
        Ok(last_elapsed)
    }

    pub async fn wait_for_condition(
        &self,
        label: &str,
        js_predicate: &str,
        timeout: Duration,
    ) -> HarnessResult<()> {
        let timeout_ms = u64::try_from(timeout.as_millis())
            .map_err(|_| HarnessError::overflow("wait_for_condition timeout_ms overflow"))?;
        let script = format!(
            r"(new Promise((resolve, reject) => {{
                const evalPred = () => {{
                    try {{
                        return Boolean({js_predicate});
                    }} catch (err) {{
                        reject(err);
                        return null;
                    }}
                }};
                if (evalPred() === true) {{
                    resolve(true);
                    return;
                }}
                const realSetTimeout = window.__vhClock ? window.__vhClock.realSetTimeout : window.setTimeout.bind(window);
                const realClearTimeout = window.__vhClock ? window.__vhClock.realClearTimeout : window.clearTimeout.bind(window);
                const realRAF = window.__vhClock ? window.__vhClock.realRAF : window.requestAnimationFrame.bind(window);
                const realCancelRAF = window.__vhClock ? window.__vhClock.realCancelRAF : window.cancelAnimationFrame.bind(window);
                let settled = false;
                let rafId = 0;
                const cleanup = () => {{
                    if (settled) return;
                    settled = true;
                    observer.disconnect();
                    document.removeEventListener('load', check, true);
                    document.removeEventListener('error', check, true);
                    document.removeEventListener('readystatechange', check);
                    window.removeEventListener('load', check);
                    if (rafId) realCancelRAF(rafId);
                    realClearTimeout(timerId);
                }};
                const check = () => {{
                    if (settled) return;
                    if (evalPred() === true) {{
                        cleanup();
                        resolve(true);
                    }}
                }};
                const observer = new MutationObserver(check);
                const target = document.documentElement || document;
                observer.observe(target, {{
                    childList: true,
                    subtree: true,
                    attributes: true,
                    characterData: true,
                }});
                document.addEventListener('load', check, true);
                document.addEventListener('error', check, true);
                document.addEventListener('readystatechange', check);
                window.addEventListener('load', check);
                const pump = () => {{
                    if (settled) return;
                    check();
                    if (!settled) {{
                        rafId = realRAF(pump);
                    }}
                }};
                rafId = realRAF(pump);
                const timerId = realSetTimeout(() => {{
                    cleanup();
                    resolve(false);
                }}, {timeout_ms});
            }}))"
        );

        let val = tokio::time::timeout(
            timeout.saturating_add(Duration::from_secs(5)),
            self.eval_json(&script),
        )
        .await
        .map_err(|_| HarnessError::assertion(format!("timed out waiting for {label}")))??;

        if val.as_bool() == Some(true) {
            Ok(())
        } else {
            Err(HarnessError::assertion(format!(
                "timed out waiting for {label}"
            )))
        }
    }

    pub async fn wait_next_real_frame(&self) -> HarnessResult<()> {
        let val = self
            .eval_json(
                r"(new Promise((resolve) => {
                    const realRAF = window.__vhClock ? window.__vhClock.realRAF : window.requestAnimationFrame.bind(window);
                    realRAF(() => resolve(true));
                }))",
            )
            .await?;
        if val.as_bool() == Some(true) {
            Ok(())
        } else {
            Err(HarnessError::cdp(
                "wait_next_real_frame",
                "real requestAnimationFrame did not resolve true",
            ))
        }
    }

    async fn dispatch_hit_tested_click(&self, label: &str, locate_js: &str) -> HarnessResult<()> {
        let script = format!(
            r"(async () => {{
                const located = ({locate_js})();
                if (!located.ok) return located;
                const el = located.el;
                el.scrollIntoView({{ block: 'center', inline: 'center' }});
                const realRAF = window.__vhClock ? window.__vhClock.realRAF : window.requestAnimationFrame.bind(window);
                await new Promise((resolve) => realRAF(() => resolve()));
                const r = el.getBoundingClientRect();
                if (r.width <= 0 || r.height <= 0) {{
                    return {{ ok: false, reason: 'target has collapsed bounds', rect: {{ x: r.x, y: r.y, width: r.width, height: r.height }} }};
                }}
                const left = Math.max(0, r.left);
                const top = Math.max(0, r.top);
                const right = Math.min(window.innerWidth, r.right);
                const bottom = Math.min(window.innerHeight, r.bottom);
                if (right <= left || bottom <= top) {{
                    return {{ ok: false, reason: 'target outside viewport after scrollIntoView', rect: {{ x: r.x, y: r.y, width: r.width, height: r.height }} }};
                }}
                const cx = (left + right) / 2;
                const cy = (top + bottom) / 2;
                const hit = document.elementFromPoint(cx, cy);
                const hitMatches = Boolean(hit && (hit === el || el.contains(hit)));
                if (!hitMatches) {{
                    return {{
                        ok: false,
                        reason: 'target is covered at visible center',
                        point: {{ x: cx, y: cy }},
                        coveredBy: hit ? {{
                            tag: hit.tagName.toLowerCase(),
                            className: String(hit.className || ''),
                            text: (hit.textContent || '').trim().slice(0, 80)
                        }} : null
                    }};
                }}
                return {{ ok: true, x: cx, y: cy }};
            }})()"
        );
        let res = self.eval_json(&script).await?;
        if res.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(HarnessError::assertion(format!(
                "{label} hit-test failed: {res}"
            )));
        }
        let cx = res
            .get("x")
            .and_then(Value::as_f64)
            .ok_or_else(|| HarnessError::assertion(format!("{label} missing click x")))?;
        let cy = res
            .get("y")
            .and_then(Value::as_f64)
            .ok_or_else(|| HarnessError::assertion(format!("{label} missing click y")))?;

        self.client
            .call_unit(
                Some(&self.session_id),
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mouseMoved",
                    "x": cx,
                    "y": cy,
                }),
            )
            .await?;
        self.client
            .call_unit(
                Some(&self.session_id),
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mousePressed",
                    "x": cx,
                    "y": cy,
                    "button": "left",
                    "clickCount": 1,
                }),
            )
            .await?;
        self.client
            .call_unit(
                Some(&self.session_id),
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mouseReleased",
                    "x": cx,
                    "y": cy,
                    "button": "left",
                    "clickCount": 1,
                }),
            )
            .await?;
        self.wait_next_real_frame().await?;
        Ok(())
    }

    pub async fn click_selector(&self, selector: &str) -> HarnessResult<()> {
        let sel_json = serde_json::to_string(selector)
            .map_err(|err| HarnessError::json("encode selector", err))?;
        let locate = format!(
            r"() => {{
                const matches = Array.from(document.querySelectorAll({sel_json}));
                const visible = matches.filter(el => {{
                    const r = el.getBoundingClientRect();
                    return r.width > 0 && r.height > 0;
                }});
                if (visible.length !== 1) {{
                    return {{ ok: false, count: visible.length, total: matches.length }};
                }}
                return {{ ok: true, el: visible[0] }};
            }}"
        );
        self.dispatch_hit_tested_click(&format!("click_selector({selector:?})"), &locate)
            .await
    }

    pub async fn click_selector_at_index(
        &self,
        selector: &str,
        expected_total: usize,
        index: usize,
    ) -> HarnessResult<()> {
        let sel_json = serde_json::to_string(selector)
            .map_err(|err| HarnessError::json("encode selector", err))?;
        let locate = format!(
            r"() => {{
                const matches = Array.from(document.querySelectorAll({sel_json}));
                if (matches.length !== {expected_total}) {{
                    return {{ ok: false, expected: {expected_total}, count: matches.length }};
                }}
                const el = matches[{index}];
                if (!el) {{
                    return {{ ok: false, reason: 'index out of range', index: {index}, count: matches.length }};
                }}
                return {{ ok: true, el }};
            }}"
        );
        self.dispatch_hit_tested_click(
            &format!(
                "click_selector_at_index({selector:?}, expected={expected_total}, idx={index})"
            ),
            &locate,
        )
        .await
    }

    pub async fn click_by_selector_and_text(
        &self,
        selector: &str,
        text_contains: &str,
    ) -> HarnessResult<()> {
        let sel_json = serde_json::to_string(selector)
            .map_err(|err| HarnessError::json("encode selector", err))?;
        let txt_json = serde_json::to_string(text_contains)
            .map_err(|err| HarnessError::json("encode text", err))?;
        let locate = format!(
            r"() => {{
                const matches = Array.from(document.querySelectorAll({sel_json})).filter(el => {{
                    const r = el.getBoundingClientRect();
                    return r.width > 0 && r.height > 0 && (el.textContent || '').includes({txt_json});
                }});
                if (matches.length !== 1) {{
                    return {{ ok: false, count: matches.length }};
                }}
                return {{ ok: true, el: matches[0] }};
            }}"
        );
        self.dispatch_hit_tested_click(
            &format!("click_by_selector_and_text({selector:?}, {text_contains:?})"),
            &locate,
        )
        .await
    }

    pub async fn verify_shipped_fonts(&self) -> HarnessResult<Vec<String>> {
        let specs_json = serde_json::to_string(SHIPPED_FONTS)
            .map_err(|err| HarnessError::json("encode font specs", err))?;
        let script = format!(
            r#"(async () => {{
                const specs = {specs_json};
                const loadErrors = [];
                for (const [family, weights] of specs) {{
                    for (const weight of weights) {{
                        try {{
                            await document.fonts.load(`${{weight}} 14px "${{family}}"`);
                        }} catch (err) {{
                            loadErrors.push(`${{family}}@${{weight}}: ${{String(err)}}`);
                        }}
                    }}
                }}
                await document.fonts.ready;

                const parseWeightRange = (raw) => {{
                    const trimmed = String(raw || '400').trim().toLowerCase();
                    if (trimmed === 'normal') return [400, 400];
                    if (trimmed === 'bold') return [700, 700];
                    const parts = trimmed.split(/\s+/).map(Number).filter(n => Number.isFinite(n));
                    if (parts.length === 1) return [parts[0], parts[0]];
                    if (parts.length >= 2) return [parts[0], parts[1]];
                    return [400, 400];
                }};

                const errorFaces = [];
                const loadedFaces = [];
                for (const face of document.fonts) {{
                    const fam = face.family.replace(/^["']|["']$/g, '');
                    if (face.status === 'error') {{
                        errorFaces.push(`${{fam}}@${{face.weight}}`);
                    }} else if (face.status === 'loaded') {{
                        loadedFaces.push({{ family: fam, range: parseWeightRange(face.weight) }});
                    }}
                }}

                const missing = [];
                const verified = [];
                for (const [family, weights] of specs) {{
                    for (const weight of weights) {{
                        const hasLoaded = loadedFaces.some(
                            f => f.family === family && weight >= f.range[0] && weight <= f.range[1]
                        );
                        const checked = document.fonts.check(`${{weight}} 14px "${{family}}"`);
                        if (!hasLoaded || !checked) {{
                            missing.push(`${{family}}@${{weight}}`);
                        }} else {{
                            verified.push(`${{family}}@${{weight}}`);
                        }}
                    }}
                }}
                return {{ verified: verified.sort(), missing, errorFaces, loadErrors }};
            }})()"#
        );
        let res = self.eval_json(&script).await?;
        let error_faces = json_str_list(res.get("errorFaces"));
        if !error_faces.is_empty() {
            return Err(HarnessError::assertion(format!(
                "font face(s) in error state: {}",
                error_faces.join(", ")
            )));
        }
        let load_errors = json_str_list(res.get("loadErrors"));
        if !load_errors.is_empty() {
            return Err(HarnessError::assertion(format!(
                "font load call(s) failed: {}",
                load_errors.join(", ")
            )));
        }
        let missing = json_str_list(res.get("missing"));
        if !missing.is_empty() {
            return Err(HarnessError::assertion(format!(
                "shipped font face(s) failed to load: {}",
                missing.join(", ")
            )));
        }
        Ok(json_str_list(res.get("verified")))
    }

    pub async fn verify_visible_images_decoded(&self) -> HarnessResult<()> {
        let script = r"(async () => {
            const realSetTimeout = window.__vhClock ? window.__vhClock.realSetTimeout : window.setTimeout.bind(window);
            const realClearTimeout = window.__vhClock ? window.__vhClock.realClearTimeout : window.clearTimeout.bind(window);
            const imgs = Array.from(document.querySelectorAll('img')).filter(img => {
                const r = img.getBoundingClientRect();
                const style = getComputedStyle(img);
                return r.width > 0 && r.height > 0 && style.visibility !== 'hidden' && style.display !== 'none';
            });
            const timedOut = [];
            for (const img of imgs) {
                if (img.loading === 'lazy') {
                    img.scrollIntoView({ block: 'nearest', inline: 'nearest' });
                }
                if (!img.complete) {
                    const ok = await new Promise((resolve) => {
                        let done = false;
                        const finish = (val) => {
                            if (done) return;
                            done = true;
                            img.removeEventListener('load', onLoad);
                            img.removeEventListener('error', onError);
                            realClearTimeout(tid);
                            resolve(val);
                        };
                        const onLoad = () => finish(true);
                        const onError = () => finish(false);
                        img.addEventListener('load', onLoad, { once: true });
                        img.addEventListener('error', onError, { once: true });
                        const tid = realSetTimeout(() => finish('timeout'), 5000);
                    });
                    if (ok === 'timeout') {
                        timedOut.push(img.getAttribute('src') || img.alt || '<img without src>');
                        continue;
                    }
                }
                if (img.decode && img.complete && img.naturalWidth > 0) {
                    try { await img.decode(); } catch (_) {}
                }
            }
            const broken = imgs
                .filter(img => !img.complete || img.naturalWidth === 0 || img.naturalHeight === 0)
                .map(img => img.getAttribute('src') || img.alt || '<img without src>');
            return { count: imgs.length, broken, timedOut };
        })()";
        let res = self.eval_json(script).await?;
        let timed_out = json_str_list(res.get("timedOut"));
        if !timed_out.is_empty() {
            return Err(HarnessError::assertion(format!(
                "visible image(s) timed out while loading: {}",
                timed_out.join(", ")
            )));
        }
        let broken = json_str_list(res.get("broken"));
        if !broken.is_empty() {
            return Err(HarnessError::assertion(format!(
                "visible image(s) failed to decode or have zero natural dimensions: {}",
                broken.join(", ")
            )));
        }
        Ok(())
    }

    pub async fn blur_and_park_pointer(&self) -> HarnessResult<()> {
        let blurred = self
            .eval_json(
                "(() => { if (document.activeElement && document.activeElement.blur) document.activeElement.blur(); return true; })()",
            )
            .await?;
        if blurred.as_bool() != Some(true) {
            return Err(HarnessError::cdp(
                "blur_and_park_pointer",
                "blur script returned unexpected value",
            ));
        }
        self.client
            .call_unit(
                Some(&self.session_id),
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mouseMoved",
                    "x": 0.0,
                    "y": 0.0,
                }),
            )
            .await?;
        Ok(())
    }

    pub async fn wait_for_geometry_stability(
        &self,
        target_selector: Option<&str>,
    ) -> HarnessResult<(u32, Vec<ScrollPositionRecord>)> {
        let target_js = match target_selector {
            Some(sel) => serde_json::to_string(sel)
                .map_err(|err| HarnessError::json("encode target selector", err))?,
            None => String::from("null"),
        };

        let scroll_script = format!(
            r"(() => {{
                const sel = {target_js};
                const root = sel ? document.querySelector(sel) : document.body;
                if (!root) return {{ ok: false, scrolls: [] }};
                if (sel) root.scrollIntoView({{ block: 'nearest', inline: 'nearest' }});
                const scrolls = [];
                let cur = root;
                while (cur && cur !== document.documentElement) {{
                    const st = getComputedStyle(cur);
                    if (st.overflowY === 'auto' || st.overflowY === 'scroll' || st.overflowX === 'auto' || st.overflowX === 'scroll') {{
                        scrolls.push({{
                            selector: cur.tagName.toLowerCase() + (cur.className ? '.' + String(cur.className).trim().split(/\s+/).slice(0, 2).join('.') : ''),
                            scroll_top: cur.scrollTop,
                            scroll_left: cur.scrollLeft,
                        }});
                    }}
                    cur = cur.parentElement;
                }}
                return {{ ok: true, scrolls }};
            }})()"
        );
        let scroll_res = self.eval_json(&scroll_script).await?;
        if scroll_res.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(HarnessError::assertion(format!(
                "stability target {target_selector:?} not found in document"
            )));
        }
        let scroll_positions: Vec<ScrollPositionRecord> =
            serde_json::from_value(scroll_res.get("scrolls").cloned().unwrap_or(Value::Null))
                .map_err(|err| HarnessError::json("decode scroll positions", err))?;

        let sample_script = format!(
            r"(() => {{
                const sel = {target_js};
                const root = sel ? document.querySelector(sel) : document.body;
                if (!root) return null;
                const nodes = [root, ...root.querySelectorAll('*')];
                const rects = [];
                for (const el of nodes) {{
                    const r = el.getBoundingClientRect();
                    if (r.width > 0 || r.height > 0) {{
                        rects.push([r.x, r.y, r.width, r.height]);
                    }}
                }}
                return rects;
            }})()"
        );

        let mut prev: Option<Vec<[f64; 4]>> = None;
        let mut stable_streak = 0_u32;
        let mut real_frames_waited = 0_u32;

        for _ in 0..60 {
            let cur_val = self.eval_json(&sample_script).await?;
            let cur: Vec<[f64; 4]> = serde_json::from_value(cur_val)
                .map_err(|err| HarnessError::json("decode geometry sample", err))?;

            let matches_prev = prev.as_ref().is_some_and(|p| {
                p.len() == cur.len()
                    && p.iter().zip(cur.iter()).all(|(a, b)| {
                        a[0].to_bits() == b[0].to_bits()
                            && a[1].to_bits() == b[1].to_bits()
                            && a[2].to_bits() == b[2].to_bits()
                            && a[3].to_bits() == b[3].to_bits()
                    })
            });

            if matches_prev {
                stable_streak += 1;
                if stable_streak >= 3 {
                    let virtual_elapsed = self
                        .eval_json("window.__vhClock ? window.__vhClock.elapsed() : 0")
                        .await?
                        .as_u64()
                        .unwrap_or(0);
                    let frames_advanced = u32::try_from(virtual_elapsed / FRAME_INTERVAL_MS)
                        .map_err(|_| HarnessError::overflow("frames_advanced overflow"))?;
                    return Ok((frames_advanced, scroll_positions));
                }
            } else {
                stable_streak = 0;
            }
            prev = Some(cur);
            self.wait_next_real_frame().await?;
            real_frames_waited += 1;
        }

        Err(HarnessError::assertion(format!(
            "geometry did not stabilize for {target_selector:?} after {real_frames_waited} real frames; inspect animation or layout churn on target"
        )))
    }

    async fn build_screenshot_params(&self, target_selector: Option<&str>) -> HarnessResult<Value> {
        let Some(sel) = target_selector else {
            return Ok(json!({ "format": "png" }));
        };
        let sel_json = serde_json::to_string(sel)
            .map_err(|err| HarnessError::json("encode clip selector", err))?;
        let box_val = self
            .eval_json(&format!(
                r"(() => {{
                    const el = document.querySelector({sel_json});
                    if (!el) return null;
                    const r = el.getBoundingClientRect();
                    return {{
                        x: r.x + window.scrollX,
                        y: r.y + window.scrollY,
                        width: r.width,
                        height: r.height
                    }};
                }})()"
            ))
            .await?;
        let raw_x = box_val
            .get("x")
            .and_then(Value::as_f64)
            .ok_or_else(|| HarnessError::assertion(format!("clip target {sel:?} missing")))?;
        let raw_y = box_val
            .get("y")
            .and_then(Value::as_f64)
            .ok_or_else(|| HarnessError::assertion(format!("clip target {sel:?} missing y")))?;
        let raw_w = box_val
            .get("width")
            .and_then(Value::as_f64)
            .ok_or_else(|| HarnessError::assertion(format!("clip target {sel:?} missing width")))?;
        let raw_h = box_val
            .get("height")
            .and_then(Value::as_f64)
            .ok_or_else(|| {
                HarnessError::assertion(format!("clip target {sel:?} missing height"))
            })?;

        let clamped_x = raw_x.max(0.0);
        let clamped_y = raw_y.max(0.0);
        let adj_w = raw_w - (clamped_x - raw_x);
        let adj_h = raw_h - (clamped_y - raw_y);

        if adj_w <= 0.0 || adj_h <= 0.0 {
            return Err(HarnessError::assertion(format!(
                "clip target {sel:?} has collapsed bounds ({adj_w}x{adj_h} after clamping)"
            )));
        }
        Ok(json!({
            "format": "png",
            "captureBeyondViewport": true,
            "clip": {
                "x": clamped_x,
                "y": clamped_y,
                "width": adj_w,
                "height": adj_h,
                "scale": 1.0,
            }
        }))
    }

    pub async fn capture_checkpoint_png(
        &self,
        target_selector: Option<&str>,
    ) -> HarnessResult<(Vec<u8>, ReadinessRecord)> {
        let loaded_fonts = self.verify_shipped_fonts().await?;
        self.verify_visible_images_decoded().await?;
        self.blur_and_park_pointer().await?;
        let (frames_advanced, scroll_positions) =
            self.wait_for_geometry_stability(target_selector).await?;

        let frozen = self
            .eval_json(
                r"(() => {
                    let s = document.getElementById('__vh-capture-freeze');
                    if (!s) {
                        s = document.createElement('style');
                        s.id = '__vh-capture-freeze';
                        s.textContent = '*, *::before, *::after { caret-color: transparent !important; animation-duration: 0s !important; animation-delay: 0s !important; animation-play-state: paused !important; transition-duration: 0s !important; transition-delay: 0s !important; }';
                        document.head.appendChild(s);
                    }
                    if (document.getAnimations) {
                        for (const anim of document.getAnimations()) {
                            try {
                                const timing = anim.effect && anim.effect.getComputedTiming ? anim.effect.getComputedTiming() : null;
                                if (timing && timing.iterations === Infinity) {
                                    anim.currentTime = 0;
                                    anim.pause();
                                } else {
                                    anim.finish();
                                }
                            } catch (_) {
                                try { anim.pause(); } catch (_) {}
                            }
                        }
                    }
                    void document.documentElement.offsetHeight;
                    return true;
                })()",
            )
            .await?;
        if frozen.as_bool() != Some(true) {
            return Err(HarnessError::cdp(
                "capture_checkpoint_png",
                "freeze script returned unexpected value",
            ));
        }

        let shot_result = async {
            let params = self.build_screenshot_params(target_selector).await?;
            self.client
                .call(Some(&self.session_id), "Page.captureScreenshot", params)
                .await
        }
        .await;

        let unfreeze = self
            .eval_json(
                "(() => { const s = document.getElementById('__vh-capture-freeze'); if (s) s.remove(); return true; })()",
            )
            .await;
        if let Err(err) = unfreeze {
            eprintln!("capture unfreeze warning: {err}");
        }

        let shot = shot_result?;
        let b64 = shot
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| HarnessError::cdp("captureScreenshot", "missing PNG data"))?;
        let png_bytes = STANDARD.decode(b64).map_err(|err| {
            HarnessError::cdp("captureScreenshot", format!("invalid base64: {err}"))
        })?;

        Ok((
            png_bytes,
            ReadinessRecord {
                loaded_fonts,
                scroll_positions,
                frames_advanced,
            },
        ))
    }

    pub async fn close(self) {
        self.closing.store(true, Ordering::Relaxed);
        self.event_task.abort();
        unregister_all_children(&self.client, &self.child_sessions);
        self.client.unregister_session(&self.session_id);
        close_target_and_context(&self.client, &self.target_id, &self.browser_context_id).await;
    }
}

struct EventLoopCtx {
    client: Arc<CdpClient>,
    events_tx: mpsc::UnboundedSender<CdpEvent>,
    allowed_origin: Url,
    allowed_origin_str: String,
    boundary: BoundaryHandle,
    closing: Arc<AtomicBool>,
    child_sessions: Arc<Mutex<HashSet<String>>>,
    load_tx: watch::Sender<u64>,
    request_urls: HashMap<String, String>,
    blocked_req_ids: HashMap<String, String>,
}

struct SessionEventLoopArgs {
    client: Arc<CdpClient>,
    events_tx: mpsc::UnboundedSender<CdpEvent>,
    allowed_origin: Url,
    allowed_origin_str: String,
    boundary: BoundaryHandle,
    closing: Arc<AtomicBool>,
    child_sessions: Arc<Mutex<HashSet<String>>>,
    load_tx: watch::Sender<u64>,
}

fn spawn_session_event_loop(
    args: SessionEventLoopArgs,
    mut events_rx: mpsc::UnboundedReceiver<CdpEvent>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut ctx = EventLoopCtx {
            client: args.client,
            events_tx: args.events_tx,
            allowed_origin: args.allowed_origin,
            allowed_origin_str: args.allowed_origin_str,
            boundary: args.boundary,
            closing: args.closing,
            child_sessions: args.child_sessions,
            load_tx: args.load_tx,
            request_urls: HashMap::new(),
            blocked_req_ids: HashMap::new(),
        };
        while let Some(ev) = events_rx.recv().await {
            handle_session_event(&mut ctx, &ev).await;
        }
    })
}

fn record_boundary_error(ctx: &EventLoopCtx, msg: String) {
    if !ctx.closing.load(Ordering::Relaxed)
        && let Err(err) = ctx.boundary.record_external_failure(msg)
    {
        eprintln!("failed to record boundary error: {err}");
    }
}

async fn handle_fetch_paused(ctx: &mut EventLoopCtx, ev: &CdpEvent) {
    let req_id = ev
        .params
        .get("requestId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let url = ev
        .params
        .get("request")
        .and_then(|r| r.get("url"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    if is_allowed_request_url(url, &ctx.allowed_origin) {
        if let Err(err) = ctx
            .client
            .call_unit(
                Some(&ev.session_id),
                "Fetch.continueRequest",
                json!({ "requestId": req_id }),
            )
            .await
        {
            record_boundary_error(
                ctx,
                format!("CDP Fetch.continueRequest failed for {url}: {err}"),
            );
        }
    } else {
        record_boundary_error(ctx, format!("blocked external request: {url}"));
        if let Some(net_id) = ev.params.get("networkId").and_then(Value::as_str) {
            let prev = ctx
                .blocked_req_ids
                .insert(net_id.to_owned(), url.to_owned());
            if prev.is_some() {
                eprintln!("duplicate blocked networkId {net_id}");
            }
        }
        if let Err(err) = ctx
            .client
            .call_unit(
                Some(&ev.session_id),
                "Fetch.failRequest",
                json!({ "requestId": req_id, "errorReason": "BlockedByClient" }),
            )
            .await
        {
            record_boundary_error(
                ctx,
                format!("CDP Fetch.failRequest failed for {url}: {err}"),
            );
        }
    }
}

async fn handle_attached_child(ctx: &EventLoopCtx, ev: &CdpEvent) {
    let Some(child_sid) = ev.params.get("sessionId").and_then(Value::as_str) else {
        return;
    };
    let sid = child_sid.to_owned();
    if let Err(err) = ctx
        .client
        .register_session_sender(&sid, ctx.events_tx.clone())
    {
        record_boundary_error(ctx, format!("child session registration failed: {err}"));
        return;
    }
    if let Ok(mut set) = ctx.child_sessions.lock() {
        let inserted = set.insert(sid.clone());
        if !inserted {
            eprintln!("child session {sid} already tracked");
        }
    }
    if let Err(err) = ctx
        .client
        .call_unit(
            Some(&sid),
            "Fetch.enable",
            json!({ "patterns": [{ "urlPattern": "*", "requestStage": "Request" }] }),
        )
        .await
    {
        record_boundary_error(
            ctx,
            format!("failed to enable Fetch on child target {sid}: {err}"),
        );
    }
    for domain in ["Network.enable", "Runtime.enable"] {
        if let Err(err) = ctx.client.call_unit(Some(&sid), domain, json!({})).await {
            eprintln!("child target {sid} {domain} warning: {err}");
        }
    }
    if let Err(err) = ctx
        .client
        .call_unit(
            Some(&sid),
            "Target.setAutoAttach",
            json!({
                "autoAttach": true,
                "waitForDebuggerOnStart": true,
                "flatten": true,
            }),
        )
        .await
    {
        eprintln!("child target {sid} Target.setAutoAttach warning: {err}");
    }
    if ev
        .params
        .get("waitingForDebugger")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        && let Err(err) = ctx
            .client
            .call_unit(Some(&sid), "Runtime.runIfWaitingForDebugger", json!({}))
            .await
    {
        record_boundary_error(ctx, format!("failed to resume child target {sid}: {err}"));
    }
}

async fn handle_session_event(ctx: &mut EventLoopCtx, ev: &CdpEvent) {
    match ev.method.as_str() {
        "Page.loadEventFired" => {
            ctx.load_tx.send_modify(|seq| *seq = seq.wrapping_add(1));
        }
        "Target.attachedToTarget" => handle_attached_child(ctx, ev).await,
        "Target.detachedFromTarget" => {
            if let Some(child_sid) = ev.params.get("sessionId").and_then(Value::as_str) {
                ctx.client.unregister_session(child_sid);
                if let Ok(mut set) = ctx.child_sessions.lock() {
                    let removed = set.remove(child_sid);
                    if !removed {
                        eprintln!("detached child session {child_sid} was not tracked");
                    }
                }
            }
        }
        "Fetch.requestPaused" => handle_fetch_paused(ctx, ev).await,
        "Network.requestWillBeSent" => {
            if let (Some(req_id), Some(url)) = (
                ev.params.get("requestId").and_then(Value::as_str),
                ev.params
                    .get("request")
                    .and_then(|r| r.get("url"))
                    .and_then(Value::as_str),
            ) {
                let prev = ctx.request_urls.insert(req_id.to_owned(), url.to_owned());
                if prev.is_some() {
                    eprintln!("requestWillBeSent replaced cached URL for redirect {req_id}");
                }
            }
        }
        "Network.webSocketCreated" => {
            if let Some(url) = ev.params.get("url").and_then(Value::as_str)
                && !is_allowed_ws_url(url, &ctx.allowed_origin)
            {
                record_boundary_error(ctx, format!("blocked external websocket attempt: {url}"));
            }
        }
        "Network.loadingFailed" => {
            record_loading_failed(ev, ctx);
        }
        "Runtime.consoleAPICalled" => {
            if !ctx.closing.load(Ordering::Relaxed)
                && ev.params.get("type").and_then(Value::as_str) == Some("error")
            {
                let text = extract_console_args(&ev.params);
                let expected = ctx.boundary.expected_failing_fixtures().unwrap_or_default();
                let excused = console_error_matches_declared_failure(
                    &text,
                    &ctx.allowed_origin_str,
                    &expected,
                );
                if !excused {
                    record_boundary_error(ctx, format!("console error: {text}"));
                }
            }
        }
        "Runtime.exceptionThrown" if !ctx.closing.load(Ordering::Relaxed) => {
            let detail = ev
                .params
                .get("exceptionDetails")
                .and_then(|d| {
                    d.get("exception")
                        .and_then(|e| e.get("description"))
                        .and_then(Value::as_str)
                        .or_else(|| d.get("text").and_then(Value::as_str))
                })
                .unwrap_or("uncaught page exception");
            record_boundary_error(ctx, format!("page exception: {detail}"));
        }
        _ => {}
    }
}

fn record_loading_failed(ev: &CdpEvent, ctx: &EventLoopCtx) {
    if ctx.closing.load(Ordering::Relaxed) {
        return;
    }
    let req_id = ev
        .params
        .get("requestId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if ctx.blocked_req_ids.contains_key(req_id)
        || ev
            .params
            .get("canceled")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        return;
    }
    let err_text = ev
        .params
        .get("errorText")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let url = ctx
        .request_urls
        .get(req_id)
        .cloned()
        .unwrap_or_else(|| String::from("<unknown>"));
    let expected = ctx.boundary.expected_failing_fixtures().unwrap_or_default();
    let excused = Url::parse(&url).is_ok_and(|u| {
        same_origin(&u, &ctx.allowed_origin) && expected.iter().any(|(path, _)| path == u.path())
    });
    if !excused {
        record_boundary_error(ctx, format!("network request failed: {url} ({err_text})"));
    }
}

fn same_origin(parsed: &Url, allowed: &Url) -> bool {
    parsed.scheme() == allowed.scheme()
        && parsed.host_str() == allowed.host_str()
        && parsed.port_or_known_default() == allowed.port_or_known_default()
}

pub fn is_allowed_request_url(raw: &str, allowed: &Url) -> bool {
    if raw == "about:blank" || raw == "about:srcdoc" || raw.starts_with("data:") {
        return true;
    }
    if let Some(inner) = raw.strip_prefix("blob:") {
        return Url::parse(inner).is_ok_and(|u| same_origin(&u, allowed));
    }
    Url::parse(raw).is_ok_and(|parsed| same_origin(&parsed, allowed))
}

pub fn is_allowed_ws_url(raw: &str, allowed: &Url) -> bool {
    let Ok(parsed) = Url::parse(raw) else {
        return false;
    };
    let expected_scheme = if allowed.scheme() == "https" {
        "wss"
    } else {
        "ws"
    };
    parsed.scheme() == expected_scheme
        && parsed.host_str() == allowed.host_str()
        && parsed.port_or_known_default() == allowed.port_or_known_default()
}

pub fn console_error_matches_declared_failure(
    text: &str,
    allowed_origin: &str,
    declared_failures: &[(String, u16)],
) -> bool {
    let origin_trimmed = allowed_origin.trim_end_matches('/');
    declared_failures.iter().any(|(path, status)| {
        let full_prefix = format!("{origin_trimmed}{path}");
        let status_token = status.to_string();
        has_exact_url_boundary(text, &full_prefix) && has_exact_word_token(text, &status_token)
    })
}

fn has_exact_url_boundary(haystack: &str, url_prefix: &str) -> bool {
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(url_prefix) {
        let abs = start + pos;
        let after_idx = abs + url_prefix.len();
        let next_char = haystack[after_idx..].chars().next();
        if matches!(
            next_char,
            None | Some('?' | '#' | ' ' | '\t' | '\n' | '\r' | '"' | '\'' | ')' | ']' | ',' | ';')
        ) {
            return true;
        }
        start = after_idx;
    }
    false
}

fn has_exact_word_token(haystack: &str, token: &str) -> bool {
    haystack
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|part| part == token)
}

fn json_str_list(val: Option<&Value>) -> Vec<String> {
    val.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn extract_console_args(params: &Value) -> String {
    let Some(args) = params.get("args").and_then(Value::as_array) else {
        return String::from("<console error>");
    };
    let parts: Vec<String> = args
        .iter()
        .map(|a| {
            a.get("value")
                .and_then(Value::as_str)
                .or_else(|| a.get("description").and_then(Value::as_str))
                .map_or_else(|| a.to_string(), ToOwned::to_owned)
        })
        .collect();
    parts.join(" ")
}

const CLOCK_INIT_SCRIPT: &str = r"
  let virtualElapsed = 0;
  let nextTimerId = 1;
  const timers = new Map();
  let nextRafId = 1;
  const rafs = new Map();
  const RealDate = Date;
  const RealSetTimeout = window.setTimeout.bind(window);
  const RealClearTimeout = window.clearTimeout.bind(window);
  const RealRAF = window.requestAnimationFrame.bind(window);
  const RealCancelRAF = window.cancelAnimationFrame.bind(window);

  function currentEpochMs() {
    return FIXED_EPOCH + virtualElapsed;
  }

  function FrozenDate(...args) {
    if (!(this instanceof FrozenDate)) {
      return new RealDate(currentEpochMs()).toString();
    }
    const inst = args.length === 0 ? new RealDate(currentEpochMs()) : new RealDate(...args);
    Object.setPrototypeOf(inst, FrozenDate.prototype);
    return inst;
  }
  FrozenDate.prototype = RealDate.prototype;
  Object.setPrototypeOf(FrozenDate, RealDate);
  FrozenDate.now = () => currentEpochMs();
  FrozenDate.parse = RealDate.parse.bind(RealDate);
  FrozenDate.UTC = RealDate.UTC.bind(RealDate);
  window.Date = FrozenDate;

  if (window.performance && typeof window.performance.now === 'function') {
    window.performance.now = () => virtualElapsed;
  }
  window.setTimeout = function(cb, delay = 0, ...args) {
    const id = nextTimerId++;
    timers.set(id, { cb, args, due: virtualElapsed + Math.max(0, Number(delay) || 0), interval: null });
    return id;
  };
  window.clearTimeout = function(id) { timers.delete(id); };
  window.setInterval = function(cb, delay = 0, ...args) {
    const id = nextTimerId++;
    const ms = Math.max(1, Number(delay) || 1);
    timers.set(id, { cb, args, due: virtualElapsed + ms, interval: ms });
    return id;
  };
  window.clearInterval = function(id) { timers.delete(id); };
  window.requestAnimationFrame = function(cb) { const id = nextRafId++; rafs.set(id, cb); return id; };
  window.cancelAnimationFrame = function(id) { rafs.delete(id); };

  function reportAsyncError(err) {
    RealSetTimeout(() => { throw err; }, 0);
  }

  window.__vhClock = {
    realSetTimeout: RealSetTimeout,
    realClearTimeout: RealClearTimeout,
    realRAF: RealRAF,
    realCancelRAF: RealCancelRAF,
    now() { return currentEpochMs(); },
    elapsed() { return virtualElapsed; },
    hasPending() { return timers.size > 0 || rafs.size > 0; },
    advance(ms) {
      virtualElapsed += Math.max(0, Number(ms) || 0);
      const dueIds = [];
      for (const [id, entry] of timers.entries()) { if (entry.due <= virtualElapsed) dueIds.push(id); }
      for (const id of dueIds) {
        const entry = timers.get(id);
        if (!entry) continue;
        if (entry.interval !== null) { entry.due = virtualElapsed + entry.interval; } else { timers.delete(id); }
        if (typeof entry.cb === 'function') {
          try {
            entry.cb(...entry.args);
          } catch (err) {
            reportAsyncError(err);
          }
        }
      }
      const currentRafs = Array.from(rafs.entries());
      rafs.clear();
      for (const [, cb] of currentRafs) {
        if (typeof cb === 'function') {
          try {
            cb(virtualElapsed);
          } catch (err) {
            reportAsyncError(err);
          }
        }
      }
      return virtualElapsed;
    },
  };
  if ('serviceWorker' in navigator) {
    try {
      Object.defineProperty(navigator.serviceWorker, 'register', {
        configurable: true,
        value: function(scriptUrl) {
          console.error('__VH_SW_BLOCKED__:' + String(scriptUrl));
          return Promise.reject(new Error('Service workers are blocked by visual harness'));
        }
      });
    } catch (_) {}
  }
  const RealWebSocket = window.WebSocket;
  if (typeof RealWebSocket === 'function') {
    window.WebSocket = function(url, protocols) {
      const resolved = new URL(String(url), window.location.href);
      const expectedProto = window.location.protocol === 'https:' ? 'wss:' : 'ws:';
      if (resolved.protocol !== expectedProto || resolved.hostname !== window.location.hostname || resolved.port !== window.location.port) {
        console.error('__VH_WS_BLOCKED__:' + resolved.href);
        throw new Error('External WebSocket blocked by visual harness: ' + resolved.href);
      }
      return protocols !== undefined ? new RealWebSocket(url, protocols) : new RealWebSocket(url);
    };
    window.WebSocket.prototype = RealWebSocket.prototype;
    window.WebSocket.CONNECTING = RealWebSocket.CONNECTING;
    window.WebSocket.OPEN = RealWebSocket.OPEN;
    window.WebSocket.CLOSING = RealWebSocket.CLOSING;
    window.WebSocket.CLOSED = RealWebSocket.CLOSED;
  }
";

fn build_init_script(theme: &str, fixed_now_ms: i64) -> String {
    format!(
        "(function() {{\n  try {{ window.localStorage.setItem('beamshift.theme', '{theme}'); if (document.documentElement) document.documentElement.setAttribute('data-theme', '{theme}'); }} catch (_) {{}}\n  const FIXED_EPOCH = {fixed_now_ms};\n{CLOCK_INIT_SCRIPT}\n}})();"
    )
}
