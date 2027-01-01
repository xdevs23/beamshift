// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use super::types::DraftRenderError;

const CDP_CALL_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone)]
pub struct CdpEvent {
    pub session_id: String,
    pub method: String,
    pub params: Value,
}

type PendingMap = HashMap<u64, oneshot::Sender<Result<Value, DraftRenderError>>>;
type SessionMap = HashMap<String, mpsc::UnboundedSender<CdpEvent>>;

pub struct CdpClient {
    next_id: AtomicU64,
    tx: mpsc::UnboundedSender<String>,
    pending: Arc<Mutex<PendingMap>>,
    sessions: Arc<Mutex<SessionMap>>,
    io_task: JoinHandle<()>,
}

impl CdpClient {
    pub async fn connect(ws_url: &str) -> Result<Arc<Self>, DraftRenderError> {
        let (ws_stream, handshake_resp) = connect_async(ws_url)
            .await
            .map_err(|err| DraftRenderError::WebSocket(Box::new(err)))?;
        if handshake_resp.status().as_u16() != 101 {
            return Err(DraftRenderError::Protocol {
                method: String::from("connect"),
                detail: format!(
                    "unexpected DevTools WebSocket handshake status {}",
                    handshake_resp.status()
                ),
            });
        }
        let (mut sink, mut stream) = ws_stream.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let pending: Arc<Mutex<PendingMap>> = Arc::new(Mutex::new(HashMap::new()));
        let sessions: Arc<Mutex<SessionMap>> = Arc::new(Mutex::new(HashMap::new()));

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
                            Err(DraftRenderError::Protocol {
                                method: String::from("cdp"),
                                detail: err.to_string(),
                            })
                        } else {
                            Ok(val.get("result").cloned().unwrap_or(Value::Null))
                        };
                        drop(tx_resp.send(outcome));
                    }
                } else if let Some(method) = val.get("method").and_then(Value::as_str) {
                    let params = val.get("params").cloned().unwrap_or(Value::Null);
                    if let Some(sid) = val.get("sessionId").and_then(Value::as_str) {
                        let sender = sessions_reader
                            .lock()
                            .ok()
                            .and_then(|map| map.get(sid).cloned());
                        if let Some(session_tx) = sender
                            && session_tx
                                .send(CdpEvent {
                                    session_id: sid.to_owned(),
                                    method: method.to_owned(),
                                    params,
                                })
                                .is_err()
                            && let Ok(mut map) = sessions_reader.lock()
                        {
                            drop(map.remove(sid));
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

    pub async fn call(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Value, DraftRenderError> {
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
            return Err(DraftRenderError::Protocol {
                method: method.to_owned(),
                detail: String::from("duplicate sessionId field"),
            });
        }
        let encoded = serde_json::to_string(&msg).map_err(DraftRenderError::Json)?;

        let (resp_tx, resp_rx) = oneshot::channel();
        {
            let mut guard = self
                .pending
                .lock()
                .map_err(|_| DraftRenderError::Protocol {
                    method: method.to_owned(),
                    detail: String::from("CDP pending map poisoned"),
                })?;
            if guard.insert(id, resp_tx).is_some() {
                return Err(DraftRenderError::Protocol {
                    method: method.to_owned(),
                    detail: String::from("duplicate CDP request id"),
                });
            }
        }

        if self.tx.send(encoded).is_err() {
            if let Ok(mut guard) = self.pending.lock() {
                drop(guard.remove(&id));
            }
            return Err(DraftRenderError::Protocol {
                method: method.to_owned(),
                detail: String::from("CDP WebSocket channel closed"),
            });
        }

        match tokio::time::timeout(CDP_CALL_TIMEOUT, resp_rx).await {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(_)) => Err(DraftRenderError::Protocol {
                method: method.to_owned(),
                detail: String::from("CDP responder dropped"),
            }),
            Err(_) => {
                if let Ok(mut guard) = self.pending.lock() {
                    drop(guard.remove(&id));
                }
                Err(DraftRenderError::Protocol {
                    method: method.to_owned(),
                    detail: String::from("CDP request timed out"),
                })
            }
        }
    }

    pub async fn call_unit(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<(), DraftRenderError> {
        let val = self.call(session_id, method, params).await?;
        if val.is_object() || val.is_null() {
            Ok(())
        } else {
            Err(DraftRenderError::Protocol {
                method: method.to_owned(),
                detail: format!("unexpected non-object result: {val}"),
            })
        }
    }

    pub fn register_session(
        &self,
        session_id: &str,
    ) -> Result<
        (
            mpsc::UnboundedSender<CdpEvent>,
            mpsc::UnboundedReceiver<CdpEvent>,
        ),
        DraftRenderError,
    > {
        let (tx, rx) = mpsc::unbounded_channel();
        self.register_session_sender(session_id, tx.clone())?;
        Ok((tx, rx))
    }

    pub fn register_session_sender(
        &self,
        session_id: &str,
        tx: mpsc::UnboundedSender<CdpEvent>,
    ) -> Result<(), DraftRenderError> {
        let mut guard = self
            .sessions
            .lock()
            .map_err(|_| DraftRenderError::Protocol {
                method: String::from("register_session"),
                detail: String::from("CDP sessions map poisoned"),
            })?;
        if guard.insert(session_id.to_owned(), tx).is_some() {
            return Err(DraftRenderError::Protocol {
                method: String::from("register_session"),
                detail: format!("duplicate session id {session_id}"),
            });
        }
        Ok(())
    }

    pub fn unregister_session(&self, session_id: &str) {
        if let Ok(mut guard) = self.sessions.lock() {
            drop(guard.remove(session_id));
        }
    }

    pub fn abort_io(&self) {
        self.io_task.abort();
    }
}

impl Drop for CdpClient {
    fn drop(&mut self) {
        self.io_task.abort();
    }
}
