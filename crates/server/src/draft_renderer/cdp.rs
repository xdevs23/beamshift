// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, watch};

use super::types::{AbortOnDrop, DraftRenderError};

const CDP_CALL_TIMEOUT: Duration = Duration::from_secs(15);
const PIPE_READ_CHUNK_BYTES: usize = 8192;

#[derive(Debug, Clone)]
pub struct CdpEvent {
    pub session_id: String,
    pub method: String,
    pub params: Value,
}

#[must_use]
pub fn encode_pipe_frame(json_payload: &str) -> Vec<u8> {
    let mut frame = Vec::with_capacity(json_payload.len() + 1);
    frame.extend_from_slice(json_payload.as_bytes());
    frame.push(0);
    frame
}

#[derive(Default)]
pub struct PipeFrameDecoder {
    buf: Vec<u8>,
}

impl PipeFrameDecoder {
    pub fn push_chunk(&mut self, chunk: &[u8]) -> Vec<Vec<u8>> {
        self.buf.extend_from_slice(chunk);
        let mut frames = Vec::new();
        let mut start = 0_usize;
        while let Some(rel_nul) = self.buf[start..].iter().position(|&byte| byte == 0) {
            let end = start + rel_nul;
            if end > start {
                frames.push(self.buf[start..end].to_vec());
            }
            start = end + 1;
        }
        if start > 0 {
            drop(self.buf.drain(..start));
        }
        frames
    }
}

struct PendingEntry {
    method: String,
    responder: oneshot::Sender<Result<Value, DraftRenderError>>,
}

#[derive(Default)]
struct PendingState {
    closed: Option<String>,
    entries: HashMap<u64, PendingEntry>,
}

type SessionMap = HashMap<String, mpsc::UnboundedSender<CdpEvent>>;

pub struct CdpClient {
    next_id: AtomicU64,
    tx: mpsc::UnboundedSender<Vec<u8>>,
    pending: Arc<Mutex<PendingState>>,
    sessions: Arc<Mutex<SessionMap>>,
    disconnect_tx: watch::Sender<Option<String>>,
    io_task: AbortOnDrop,
}

impl CdpClient {
    pub fn from_transport<W, R>(mut writer: W, mut reader: R) -> Arc<Self>
    where
        W: AsyncWrite + Unpin + Send + 'static,
        R: AsyncRead + Unpin + Send + 'static,
    {
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let pending = Arc::new(Mutex::new(PendingState::default()));
        let sessions: Arc<Mutex<SessionMap>> = Arc::new(Mutex::new(HashMap::new()));
        let (disconnect_tx, disconnect_rx) = watch::channel(None);
        drop(disconnect_rx);

        let pending_reader = Arc::clone(&pending);
        let sessions_reader = Arc::clone(&sessions);
        let disconnect_reader = disconnect_tx.clone();

        let io_handle = tokio::spawn(async move {
            let (writer_err_tx, mut writer_err_rx) = oneshot::channel::<String>();
            let writer_guard = AbortOnDrop::new(tokio::spawn(async move {
                while let Some(frame) = rx.recv().await {
                    if let Err(err) = writer.write_all(&frame).await {
                        drop(writer_err_tx.send(format!("CDP pipe write failed: {err}")));
                        return;
                    }
                    if let Err(err) = writer.flush().await {
                        drop(writer_err_tx.send(format!("CDP pipe flush failed: {err}")));
                        return;
                    }
                }
            }));

            let mut decoder = PipeFrameDecoder::default();
            let mut chunk = [0_u8; PIPE_READ_CHUNK_BYTES];
            let disconnect_reason = loop {
                tokio::select! {
                    biased;
                    writer_err = &mut writer_err_rx => {
                        break writer_err.unwrap_or_else(|_| String::from("CDP pipe writer closed"));
                    }
                    read_res = reader.read(&mut chunk) => {
                        match read_res {
                            Ok(0) => break String::from("CDP pipe closed (EOF)"),
                            Ok(n) => {
                                for frame in decoder.push_chunk(&chunk[..n]) {
                                    dispatch_incoming_frame(
                                        &frame,
                                        &pending_reader,
                                        &sessions_reader,
                                    );
                                }
                            }
                            Err(err) => break format!("CDP pipe read failed: {err}"),
                        }
                    }
                }
            };

            writer_guard.abort();
            fail_all_pending_and_sessions(
                &pending_reader,
                &sessions_reader,
                &disconnect_reader,
                &disconnect_reason,
            );
        });

        Arc::new(Self {
            next_id: AtomicU64::new(1),
            tx,
            pending,
            sessions,
            disconnect_tx,
            io_task: AbortOnDrop::new(io_handle),
        })
    }

    #[must_use]
    pub fn subscribe_disconnect(&self) -> watch::Receiver<Option<String>> {
        self.disconnect_tx.subscribe()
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
        let frame = encode_pipe_frame(&encoded);

        let (resp_tx, resp_rx) = oneshot::channel();
        {
            let mut guard = self
                .pending
                .lock()
                .map_err(|_| DraftRenderError::Protocol {
                    method: method.to_owned(),
                    detail: String::from("CDP pending map poisoned"),
                })?;
            if let Some(ref reason) = guard.closed {
                return Err(DraftRenderError::Protocol {
                    method: method.to_owned(),
                    detail: reason.clone(),
                });
            }
            if guard
                .entries
                .insert(
                    id,
                    PendingEntry {
                        method: method.to_owned(),
                        responder: resp_tx,
                    },
                )
                .is_some()
            {
                return Err(DraftRenderError::Protocol {
                    method: method.to_owned(),
                    detail: String::from("duplicate CDP request id"),
                });
            }
        }

        if self.tx.send(frame).is_err() {
            if let Ok(mut guard) = self.pending.lock() {
                drop(guard.entries.remove(&id));
            }
            return Err(DraftRenderError::Protocol {
                method: method.to_owned(),
                detail: String::from("CDP pipe channel closed"),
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
                    drop(guard.entries.remove(&id));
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
        fail_all_pending_and_sessions(
            &self.pending,
            &self.sessions,
            &self.disconnect_tx,
            "CDP transport aborted",
        );
    }
}

fn dispatch_incoming_frame(
    frame: &[u8],
    pending: &Mutex<PendingState>,
    sessions: &Mutex<SessionMap>,
) {
    let Ok(val) = serde_json::from_slice::<Value>(frame) else {
        return;
    };
    if let Some(id) = val.get("id").and_then(Value::as_u64) {
        let entry = pending
            .lock()
            .ok()
            .and_then(|mut state| state.entries.remove(&id));
        if let Some(PendingEntry { method, responder }) = entry {
            let outcome = if let Some(err) = val.get("error") {
                Err(DraftRenderError::Protocol {
                    method,
                    detail: err.to_string(),
                })
            } else {
                Ok(val.get("result").cloned().unwrap_or(Value::Null))
            };
            drop(responder.send(outcome));
        }
    } else if let Some(method) = val.get("method").and_then(Value::as_str) {
        let params = val.get("params").cloned().unwrap_or(Value::Null);
        if let Some(sid) = val.get("sessionId").and_then(Value::as_str) {
            let sender = sessions.lock().ok().and_then(|map| map.get(sid).cloned());
            if let Some(session_tx) = sender
                && session_tx
                    .send(CdpEvent {
                        session_id: sid.to_owned(),
                        method: method.to_owned(),
                        params,
                    })
                    .is_err()
                && let Ok(mut map) = sessions.lock()
            {
                drop(map.remove(sid));
            }
        }
    }
}

fn fail_all_pending_and_sessions(
    pending: &Mutex<PendingState>,
    sessions: &Mutex<SessionMap>,
    disconnect_tx: &watch::Sender<Option<String>>,
    reason: &str,
) {
    let drained: Vec<PendingEntry> = if let Ok(mut state) = pending.lock() {
        if state.closed.is_none() {
            state.closed = Some(reason.to_owned());
        }
        state.entries.drain().map(|(_, entry)| entry).collect()
    } else {
        Vec::new()
    };
    for PendingEntry { method, responder } in drained {
        drop(responder.send(Err(DraftRenderError::Protocol {
            method,
            detail: reason.to_owned(),
        })));
    }
    if let Ok(mut map) = sessions.lock() {
        map.clear();
    }
    drop(disconnect_tx.send_replace(Some(reason.to_owned())));
}
