// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use beamshift_contracts::{TermClientMessage, TermServerMessage};
use beamshift_core::terminal::{TabId, TerminalBackend, TerminalSize};
use beamshift_pty::{ClipboardStoreUpdate, TermSubscription};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::broadcast::error::RecvError;
use tracing::{debug, warn};

use crate::routes::ServerContext;

pub async fn upgrade(
    upgrade: WebSocketUpgrade,
    Path(tab_id): Path<String>,
    State(context): State<Arc<ServerContext>>,
) -> Response {
    let id = TabId::new(tab_id);
    let Ok(subscription) = context.pty.subscribe(&id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    upgrade.on_upgrade(move |socket| serve_terminal(socket, id, subscription, context))
}

async fn serve_terminal(
    socket: WebSocket,
    tab_id: TabId,
    subscription: TermSubscription,
    context: Arc<ServerContext>,
) {
    let TermSubscription {
        snapshot,
        updates: mut rx,
        clipboard_stores: mut clipboard_rx,
    } = subscription;
    let (mut sink, mut stream) = socket.split();

    if send_term_message(&mut sink, &snapshot).await.is_err() {
        return;
    }

    let shutdown = context.shutdown.clone();
    loop {
        tokio::select! {
            () = shutdown.cancelled() => {
                let _closed = sink.send(Message::Close(None)).await;
                break;
            }
            incoming = stream.next() => {
                let Some(frame_result) = incoming else {
                    break;
                };
                match frame_result {
                    Ok(Message::Text(text)) => {
                        handle_client_message(&context, &tab_id, text.as_str());
                    }
                    Ok(Message::Ping(payload)) => {
                        if sink.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Ok(Message::Close(_)) => break,
                    Ok(Message::Pong(_) | Message::Binary(_)) => {}
                    Err(error) => {
                        debug!(tab = %tab_id, %error, "terminal WebSocket ended");
                        break;
                    }
                }
            }
            outbound = rx.recv() => {
                match outbound {
                    Ok(message) => {
                        if send_term_message(&mut sink, &message).await.is_err() {
                            break;
                        }
                    }
                    Err(RecvError::Lagged(_)) => {
                        match context.pty.subscribe(&tab_id) {
                            Ok(fresh) => {
                                rx = fresh.updates;
                                if send_term_message(&mut sink, &fresh.snapshot).await.is_err() {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    Err(RecvError::Closed) => break,
                }
            }
            stored = clipboard_rx.changed() => {
                if stored.is_err() {
                    break;
                }
                let latest = clipboard_rx.borrow_and_update().clone();
                if let Some(update) = latest
                    && send_clipboard_store(&mut sink, &tab_id, &update).await.is_err()
                {
                    break;
                }
            }
        }
    }
}

fn handle_client_message(context: &ServerContext, tab_id: &TabId, text: &str) {
    let Ok(message) = serde_json::from_str::<TermClientMessage>(text) else {
        debug!(tab = %tab_id, "ignoring unrecognized terminal client message");
        return;
    };

    match message {
        TermClientMessage::Input { data } => {
            if let Err(err) = context.pty.write_input(tab_id, data.as_bytes()) {
                warn!(tab = %tab_id, %err, "failed to write terminal input");
            }
        }
        TermClientMessage::Resize { cols, rows } => {
            if let Some(size) = TerminalSize::new(cols.clamp(2, 500), rows.clamp(2, 200))
                && let Err(err) = context.pty.resize(tab_id, size)
            {
                warn!(tab = %tab_id, %err, "failed to resize terminal");
            }
        }
        TermClientMessage::Scroll { delta } => {
            if let Err(err) = context.pty.scroll(tab_id, delta) {
                warn!(tab = %tab_id, %err, "failed to scroll terminal");
            }
        }
    }
}

async fn send_clipboard_store(
    sink: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    tab_id: &TabId,
    update: &ClipboardStoreUpdate,
) -> Result<(), ()> {
    debug!(tab = %tab_id, seq = update.seq, "forwarding OSC 52 clipboard text");
    let message = TermServerMessage::ClipboardCopy {
        text: String::from(&*update.text),
    };
    send_term_message(sink, &message).await
}

async fn send_term_message(
    sink: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    message: &TermServerMessage,
) -> Result<(), ()> {
    let Ok(encoded) = serde_json::to_string(message) else {
        return Err(());
    };
    sink.send(Message::Text(encoded.into()))
        .await
        .map_err(|_| ())
}
