// SPDX-License-Identifier: AGPL-3.0-only

use std::future::pending;
use std::panic::resume_unwind;
use std::sync::{Arc, Mutex, PoisonError};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ws::{WebSocket, WebSocketUpgrade};
use axum::http::StatusCode;
use axum::http::header::CONNECTION;
use axum::routing::{any, get, post};
use bytes::Bytes;
use futures_util::{StreamExt, stream};
use tokio::sync::mpsc;

pub fn router() -> Router {
    Router::new()
        .route("/api/health", get(|| async { "healthy" }))
        .route("/echo", post(|body: Body| async { body }))
        .route(
            "/connection-header",
            get(|| async { ([(CONNECTION, "keep-alive")], "stripped") }),
        )
        .route(
            "/reject-upload",
            post(|| async { (StatusCode::PAYLOAD_TOO_LARGE, "too large") }),
        )
        .route(
            "/never-reads-body",
            post(|body: Body| async move {
                pending::<()>().await;
                drop(body);
            }),
        )
        .route(
            "/echo-socket",
            any(|upgrade: WebSocketUpgrade| async { upgrade.on_upgrade(echo_socket) }),
        )
        .route(
            "/panic-in-handler",
            get(|| async {
                if true {
                    resume_unwind(Box::new("handler panic"));
                }
            }),
        )
        .route("/panic-in-body", get(|| async { panicking_body() }))
}

async fn echo_socket(mut socket: WebSocket) {
    while let Some(Ok(message)) = socket.recv().await {
        if socket.send(message).await.is_err() {
            break;
        }
    }
}

fn panicking_body() -> Body {
    let first = stream::iter([Ok::<_, std::io::Error>(Bytes::from_static(b"partial"))]);
    let panics = stream::once(async { resume_unwind(Box::new("body panic")) });
    Body::from_stream(first.chain(panics))
}

pub fn named_router(name: &'static str) -> Router {
    router().route("/name", get(move || async move { name }))
}

#[derive(Clone, Default)]
pub struct StoredUploads {
    bodies: Arc<Mutex<Vec<Bytes>>>,
}

impl StoredUploads {
    pub fn router(&self) -> Router {
        let uploads = self.clone();
        router().route(
            "/store",
            post(move |body: Body| async move {
                match to_bytes(body, usize::MAX).await {
                    Ok(body) => {
                        uploads
                            .bodies
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push(body);
                        StatusCode::CREATED
                    }
                    Err(_) => StatusCode::BAD_REQUEST,
                }
            }),
        )
    }

    pub fn bodies(&self) -> Vec<Bytes> {
        self.bodies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum HandlerEvent {
    Started,
    Dropped,
}

struct ReportsDrop {
    events: mpsc::UnboundedSender<HandlerEvent>,
}

impl ReportsDrop {
    fn start(events: &mpsc::UnboundedSender<HandlerEvent>) -> Self {
        assert!(events.send(HandlerEvent::Started).is_ok());
        Self {
            events: events.clone(),
        }
    }
}

impl Drop for ReportsDrop {
    fn drop(&mut self) {
        if self.events.send(HandlerEvent::Dropped).is_err() {
            eprintln!("test ended before the handler was dropped");
        }
    }
}

pub fn unfinished_router() -> (Router, mpsc::UnboundedReceiver<HandlerEvent>) {
    let (events, received) = mpsc::unbounded_channel();
    let body_events = events.clone();
    let router = router()
        .route(
            "/never-responds",
            get(move || async move {
                let guard = ReportsDrop::start(&events);
                pending::<()>().await;
                drop(guard);
            }),
        )
        .route(
            "/never-finishes-body",
            get(move || async move {
                let guard = ReportsDrop::start(&body_events);
                let first = stream::iter([Ok::<_, std::io::Error>(Bytes::from_static(b"first"))]);
                let unfinished = stream::once(async move {
                    pending::<()>().await;
                    drop(guard);
                    Ok(Bytes::new())
                });
                Body::from_stream(first.chain(unfinished))
            }),
        );
    (router, received)
}
