// SPDX-License-Identifier: AGPL-3.0-only

use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use tokio::fs;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::types::{DraftRenderError, encode_hex};

const DRAFT_RENDER_CSP: &str = "\
default-src 'none'; \
script-src 'unsafe-inline'; \
style-src 'unsafe-inline' 'self' data:; \
img-src data: blob: 'self'; \
font-src 'self' data:; \
connect-src 'none'; \
frame-src 'none'; \
object-src 'none'; \
media-src data:; \
base-uri 'none'; \
form-action 'none'";

const ALLOWED_SHIPPED_FONTS: &[&str] = &[
    "MonaSans.woff2",
    "Figtree-latin.woff2",
    "Figtree-latin-ext.woff2",
    "IosevkaTermNerdFontMono-Regular.woff2",
    "IosevkaTermNerdFontMono-Medium.woff2",
    "IosevkaTermNerdFontMono-SemiBold.woff2",
    "IosevkaTermNerdFontMono-Bold.woff2",
];

struct LoopbackDraftState {
    token: String,
    html_bytes: Bytes,
    fonts_dir: Option<PathBuf>,
}

pub struct LoopbackDraftServer {
    port: u16,
    token: String,
    shutdown_tx: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
}

impl LoopbackDraftServer {
    pub async fn start(
        html_bytes: Vec<u8>,
        fonts_dir: Option<PathBuf>,
    ) -> Result<Self, DraftRenderError> {
        let mut token_raw = [0_u8; 16];
        getrandom::fill(&mut token_raw).map_err(|err| {
            DraftRenderError::LoopbackServer(std::io::Error::other(format!(
                "random token generation failed: {err}"
            )))
        })?;
        let token = encode_hex(&token_raw);

        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .map_err(DraftRenderError::LoopbackServer)?;
        let port = listener
            .local_addr()
            .map_err(DraftRenderError::LoopbackServer)?
            .port();

        let state = Arc::new(LoopbackDraftState {
            token: token.clone(),
            html_bytes: Bytes::from(html_bytes),
            fonts_dir,
        });

        let app = Router::new()
            .route("/{token}/draft.html", get(serve_draft_html))
            .route("/assets/fonts/{file_name}", get(serve_shipped_font))
            .route("/fonts/{file_name}", get(serve_shipped_font))
            .with_state(state);

        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let server = axum::serve(listener, app).with_graceful_shutdown(async move {
                drop(shutdown_rx.await);
            });
            if let Err(err) = server.await {
                tracing::warn!(%err, "loopback draft renderer HTTP server stopped with error");
            }
        });

        Ok(Self {
            port,
            token,
            shutdown_tx: Some(shutdown_tx),
            task: Some(task),
        })
    }

    #[must_use]
    pub const fn port(&self) -> u16 {
        self.port
    }

    #[must_use]
    pub fn draft_url(&self) -> String {
        format!("http://127.0.0.1:{}/{}/draft.html", self.port, self.token)
    }

    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take()
            && tx.send(()).is_err()
        {
            tracing::debug!("loopback draft server already shut down");
        }
        if let Some(task) = self.task.take() {
            task.abort();
            drop(task.await);
        }
    }
}

impl Drop for LoopbackDraftServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take()
            && tx.send(()).is_err()
        {
            tracing::debug!("loopback draft server already shut down on drop");
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

async fn serve_draft_html(
    State(state): State<Arc<LoopbackDraftState>>,
    Path(token): Path<String>,
) -> Response {
    if token != state.token {
        return StatusCode::NOT_FOUND.into_response();
    }
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            (
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static(DRAFT_RENDER_CSP),
            ),
        ],
        state.html_bytes.clone(),
    )
        .into_response()
}

async fn serve_shipped_font(
    State(state): State<Arc<LoopbackDraftState>>,
    Path(file_name): Path<String>,
) -> Response {
    let Some(allowed_name) = ALLOWED_SHIPPED_FONTS
        .iter()
        .copied()
        .find(|candidate| *candidate == file_name)
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(fonts_dir) = state.fonts_dir.as_ref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let path = fonts_dir.join(allowed_name);
    let Ok(bytes) = fs::read(&path).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("font/woff2")),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        Bytes::from(bytes),
    )
        .into_response()
}
