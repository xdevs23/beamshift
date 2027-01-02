// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::VecDeque;
use std::error::Error;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex as StdMutex};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use beamshift_actor::lock_unpoison;
use beamshift_contracts::llm::{ProviderInstanceId, ProviderKind};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper_util::rt::TokioIo;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::model_execution::registry::{
    NativeProviderBackend, NativeStreamFuture, NativeStreamReceiver,
};
use crate::model_execution::types::{NativeStreamEvent, NativeTurnError, NativeTurnRequest};

use super::mock_wire::{
    MockWireError, MockWireEvent, RecordedHttpRequest, decode_wire_error, decode_wire_event,
    encode_request,
};

#[derive(Debug, Clone)]
pub(super) enum MockHttpReply {
    PreResponseError {
        status: StatusCode,
        error: MockWireError,
    },
    StreamEvents(Vec<MockWireEvent>),
}

type ReplyFactory = Arc<dyn Fn(&RecordedHttpRequest) -> MockHttpReply + Send + Sync>;

struct MockServerState {
    scripted: StdMutex<VecDeque<MockHttpReply>>,
    dynamic: StdMutex<Option<ReplyFactory>>,
    recorded: StdMutex<Vec<RecordedHttpRequest>>,
}

pub(super) struct LoopbackMockServer {
    pub(super) addr: SocketAddr,
    state: Arc<MockServerState>,
    shutdown: CancellationToken,
    handle: JoinHandle<()>,
}

impl LoopbackMockServer {
    pub(super) async fn start() -> Result<Self, Box<dyn Error>> {
        let state = Arc::new(MockServerState {
            scripted: StdMutex::new(VecDeque::new()),
            dynamic: StdMutex::new(None),
            recorded: StdMutex::new(Vec::new()),
        });
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let shutdown = CancellationToken::new();
        let router = Router::new()
            .route("/v1/stream", post(handle_mock_stream))
            .with_state(Arc::clone(&state));
        let stop = shutdown.clone();
        let handle = tokio::spawn(async move {
            let server = axum::serve(listener, router).with_graceful_shutdown(async move {
                stop.cancelled().await;
            });
            if let Err(err) = server.await {
                tracing::debug!(%err, "loopback mock provider server exited with error");
            }
        });
        Ok(Self {
            addr,
            state,
            shutdown,
            handle,
        })
    }

    pub(super) fn push_reply(&self, reply: MockHttpReply) {
        lock_unpoison(&self.state.scripted).push_back(reply);
    }

    pub(super) fn set_dynamic_handler(&self, handler: ReplyFactory) {
        let prev = lock_unpoison(&self.state.dynamic).replace(handler);
        drop(prev);
    }

    pub(super) fn recorded_requests(&self) -> Vec<RecordedHttpRequest> {
        lock_unpoison(&self.state.recorded).clone()
    }

    pub(super) fn backend(
        &self,
        instance_id: ProviderInstanceId,
        kind: ProviderKind,
    ) -> Arc<LoopbackHttpNativeBackend> {
        Arc::new(LoopbackHttpNativeBackend {
            instance_id,
            kind,
            addr: self.addr,
        })
    }

    pub(super) async fn shutdown(self) {
        self.shutdown.cancel();
        if let Err(err) = self.handle.await {
            tracing::debug!(%err, "loopback mock provider task join failed");
        }
    }
}

async fn handle_mock_stream(
    State(state): State<Arc<MockServerState>>,
    Json(req): Json<RecordedHttpRequest>,
) -> Response {
    lock_unpoison(&state.recorded).push(req.clone());
    let next_reply = lock_unpoison(&state.scripted).pop_front().or_else(|| {
        lock_unpoison(&state.dynamic)
            .as_ref()
            .map(|handler| handler(&req))
    });
    let Some(reply) = next_reply else {
        let err = MockWireError::ClientError {
            status_code: 500,
            message: String::from("no scripted mock response available"),
        };
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(err)).into_response();
    };
    match reply {
        MockHttpReply::PreResponseError { status, error } => (status, Json(error)).into_response(),
        MockHttpReply::StreamEvents(events) => {
            let mut body = String::new();
            for event in events {
                if let Ok(line) = serde_json::to_string(&event) {
                    body.push_str(&line);
                    body.push('\n');
                }
            }
            (StatusCode::OK, body).into_response()
        }
    }
}

pub(super) struct LoopbackHttpNativeBackend {
    instance_id: ProviderInstanceId,
    kind: ProviderKind,
    addr: SocketAddr,
}

async fn send_mock_http_request(
    addr: SocketAddr,
    payload: Vec<u8>,
) -> Result<(StatusCode, Bytes), NativeTurnError> {
    let stream = TcpStream::connect(addr)
        .await
        .map_err(|err| NativeTurnError::Connectivity {
            message: err.to_string(),
        })?;
    let io = TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
        .await
        .map_err(|err| NativeTurnError::Connectivity {
            message: err.to_string(),
        })?;
    let conn_task = tokio::spawn(async move {
        if let Err(err) = conn.await {
            tracing::debug!(%err, "mock http client connection closed");
        }
    });
    let http_req = Request::builder()
        .method("POST")
        .uri("/v1/stream")
        .header("host", addr.to_string())
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(payload)))
        .map_err(|err| NativeTurnError::ClientError {
            status_code: None,
            message: err.to_string(),
        })?;
    let resp =
        sender
            .send_request(http_req)
            .await
            .map_err(|err| NativeTurnError::Connectivity {
                message: err.to_string(),
            })?;
    let status = resp.status();
    let collected = resp
        .into_body()
        .collect()
        .await
        .map_err(|err| NativeTurnError::Connectivity {
            message: err.to_string(),
        })?
        .to_bytes();
    drop(conn_task);
    Ok((status, collected))
}

fn spawn_mock_event_stream(text: String) -> NativeStreamReceiver {
    let (tx, rx): (
        mpsc::Sender<Result<NativeStreamEvent, NativeTurnError>>,
        NativeStreamReceiver,
    ) = mpsc::channel(64);
    let spawn_handle = tokio::spawn(async move {
        for line in text.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let parsed: Result<MockWireEvent, _> = serde_json::from_str(line);
            match parsed {
                Ok(wire_ev) => match decode_wire_event(wire_ev) {
                    Ok(events) => {
                        for ev in events {
                            if tx.send(Ok(ev)).await.is_err() {
                                return;
                            }
                        }
                    }
                    Err(err) => {
                        let sent = tx.send(Err(err)).await.is_ok();
                        tracing::debug!(sent, "forwarded mock stream error");
                        return;
                    }
                },
                Err(err) => {
                    let sent = tx
                        .send(Err(NativeTurnError::ClientError {
                            status_code: None,
                            message: err.to_string(),
                        }))
                        .await
                        .is_ok();
                    tracing::debug!(sent, "forwarded mock decode error");
                    return;
                }
            }
        }
    });
    drop(spawn_handle);
    rx
}

impl NativeProviderBackend for LoopbackHttpNativeBackend {
    fn provider_instance_id(&self) -> &ProviderInstanceId {
        &self.instance_id
    }

    fn provider_kind(&self) -> ProviderKind {
        self.kind
    }

    fn stream_turn(
        &self,
        request: NativeTurnRequest,
        cancel: CancellationToken,
    ) -> NativeStreamFuture<'_> {
        let addr = self.addr;
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(NativeTurnError::Cancelled);
            }
            let payload = serde_json::to_vec(&encode_request(&request)).map_err(|err| {
                NativeTurnError::ClientError {
                    status_code: None,
                    message: err.to_string(),
                }
            })?;
            let (status, collected) = send_mock_http_request(addr, payload).await?;
            if !status.is_success() {
                let wire_err: MockWireError =
                    serde_json::from_slice(&collected).unwrap_or(MockWireError::ClientError {
                        status_code: status.as_u16(),
                        message: String::from_utf8_lossy(&collected).into_owned(),
                    });
                return Err(decode_wire_error(wire_err));
            }
            let text = String::from_utf8_lossy(&collected).into_owned();
            Ok(spawn_mock_event_stream(text))
        })
    }
}
