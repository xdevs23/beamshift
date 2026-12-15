// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::IntoResponse;
use beamshift_contracts::{
    ChangeTopic as WireTopic, ClientMessage, PROTOCOL_VERSION, ServerMessage,
};
use beamshift_core::change::ChangeTopic;
use beamshift_core::store::Database;
use beamshift_ledger::bus::AttachOutcome;
use futures_util::{SinkExt, StreamExt};
use tracing::{debug, warn};

use crate::routes::ServerContext;

pub async fn upgrade(
    upgrade: WebSocketUpgrade,
    State(context): State<Arc<ServerContext>>,
) -> impl IntoResponse {
    upgrade.on_upgrade(move |socket| serve_socket(socket, context))
}

async fn serve_socket(socket: WebSocket, context: Arc<ServerContext>) {
    let (mut sink, mut stream) = socket.split();

    let schema_version = match context.store.status() {
        Ok(status) => status.schema_version.as_u32(),
        Err(error) => {
            warn!(%error, "failed to read store status for WebSocket handshake");
            let _close_result = sink.send(Message::Close(None)).await;
            return;
        }
    };

    let hello = ServerMessage::Hello {
        server_version: env!("CARGO_PKG_VERSION").to_owned(),
        protocol_version: PROTOCOL_VERSION,
        schema_version,
        boot_id: Some(context.boot_id.clone()),
    };
    if send_message(&mut sink, &hello).await.is_err() {
        return;
    }

    let (mut changes, _fresh_attach_replays_nothing) = context.bus.attach(None);
    let mut last_seen_seq = None;
    let shutdown = context.shutdown.clone();

    loop {
        tokio::select! {
            () = shutdown.cancelled() => {
                let _close_result = sink.send(Message::Close(None)).await;
                break;
            }
            incoming = stream.next() => {
                let Some(frame_result) = incoming else {
                    break;
                };
                match frame_result {
                    Ok(Message::Text(text)) => {
                        if handle_client_text(&mut sink, text.as_str()).await.is_err() {
                            break;
                        }
                    }
                    Ok(Message::Close(_)) => break,
                    Ok(Message::Ping(payload)) => {
                        if sink.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Ok(Message::Pong(_) | Message::Binary(_)) => {}
                    Err(error) => {
                        debug!(%error, "WebSocket read ended");
                        break;
                    }
                }
            }
            pushed = changes.recv() => {
                let topic = if let Some(envelope) = pushed {
                    last_seen_seq = Some(envelope.seq);
                    map_topic(envelope.event.topic)
                } else {
                    let (reattached, outcome) = context.bus.attach(last_seen_seq);
                    changes = reattached;
                    if let AttachOutcome::Replayed { .. } = outcome {
                        continue;
                    }
                    WireTopic::System
                };
                let outbound = ServerMessage::Changed { topic };
                if send_message(&mut sink, &outbound).await.is_err() {
                    break;
                }
            }
        }
    }
}

async fn handle_client_text(
    sink: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    text: &str,
) -> Result<(), ()> {
    let Ok(message) = serde_json::from_str::<ClientMessage>(text) else {
        debug!("ignoring unrecognized client WebSocket message");
        return Ok(());
    };
    match message {
        ClientMessage::Ping { seq } => send_message(sink, &ServerMessage::Pong { seq }).await,
    }
}

async fn send_message(
    sink: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    message: &ServerMessage,
) -> Result<(), ()> {
    let Ok(encoded) = serde_json::to_string(message) else {
        return Err(());
    };
    sink.send(Message::Text(encoded.into()))
        .await
        .map_err(|_| ())
}

const fn map_topic(topic: ChangeTopic) -> WireTopic {
    match topic {
        ChangeTopic::System => WireTopic::System,
        ChangeTopic::Projects => WireTopic::Projects,
        ChangeTopic::Tabs => WireTopic::Tabs,
        ChangeTopic::Board => WireTopic::Board,
        ChangeTopic::Ledger => WireTopic::Ledger,
        ChangeTopic::Catalog => WireTopic::Catalog,
        ChangeTopic::Hostdo => WireTopic::Hostdo,
        ChangeTopic::Voice => WireTopic::Voice,
        ChangeTopic::Schedules => WireTopic::Schedules,
    }
}
