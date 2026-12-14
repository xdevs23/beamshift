// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use beamshift_contracts::{TermClientMessage, TermServerMessage};
use beamshift_core::terminal::TabId;
use beamshift_daemon_protocol::client::{
    DaemonClient, DaemonClientError, TabStreamMessage, TabStreamReader, TabStreamWriter,
    TabSubscription,
};
use beamshift_daemon_protocol::protocol::{DaemonCapability, TabStreamInbound};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::clipboard::ClipboardBroker;
use crate::routes::ServerContext;

pub async fn upgrade(
    upgrade: WebSocketUpgrade,
    Path(tab_id): Path<String>,
    State(context): State<Arc<ServerContext>>,
) -> Response {
    let id = TabId::new(tab_id);
    match context.daemon.subscribe_tab(&id).await {
        Ok(Some(subscription)) => {
            upgrade.on_upgrade(move |socket| serve_terminal(socket, id, subscription, context))
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(err) => {
            warn!(tab = %id, error = &err as &dyn Error, "failed to subscribe to terminal tab");
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
    }
}

async fn serve_terminal(
    socket: WebSocket,
    tab_id: TabId,
    subscription: TabSubscription,
    context: Arc<ServerContext>,
) {
    let TabSubscription {
        snapshot,
        reader,
        writer,
    } = subscription;
    let (mut sink, stream) = socket.split();

    if send_term_message(&mut sink, &snapshot).await.is_err() {
        return;
    }

    let stop = context.shutdown.child_token();
    let to_daemon = async {
        pump_browser_to_daemon(stream, writer, &context.daemon, &tab_id, &stop).await;
        stop.cancel();
    };
    let to_browser = async {
        pump_daemon_to_browser(reader, &mut sink, &tab_id, &context.clipboard, &stop).await;
        stop.cancel();
    };
    let ((), ()) = tokio::join!(to_daemon, to_browser);

    if context.shutdown.is_cancelled()
        && let Err(error) = sink.send(Message::Close(None)).await
    {
        debug!(tab = %tab_id, %error, "failed to close terminal WebSocket");
    }
}

async fn pump_browser_to_daemon(
    mut stream: SplitStream<WebSocket>,
    mut terminal: TabStreamWriter,
    daemon: &DaemonClient,
    tab_id: &TabId,
    stop: &CancellationToken,
) {
    loop {
        let incoming = tokio::select! {
            () = stop.cancelled() => return,
            incoming = stream.next() => incoming,
        };
        let text = match incoming {
            Some(Ok(Message::Text(text))) => text,
            Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Binary(_))) => continue,
            Some(Ok(Message::Close(_))) | None => return,
            Some(Err(error)) => {
                debug!(tab = %tab_id, %error, "terminal WebSocket ended");
                return;
            }
        };
        let Ok(message) = serde_json::from_str::<TermClientMessage>(text.as_str()) else {
            debug!(tab = %tab_id, "ignoring unrecognized terminal client message");
            continue;
        };
        let sent = tokio::select! {
            () = stop.cancelled() => return,
            sent = forward_client_message(&mut terminal, daemon, tab_id, message) => sent,
        };
        if let Err(err) = sent {
            warn!(tab = %tab_id, error = &err as &dyn Error, "failed to forward terminal input");
            return;
        }
    }
}

async fn pump_daemon_to_browser(
    mut terminal: TabStreamReader,
    sink: &mut SplitSink<WebSocket, Message>,
    tab_id: &TabId,
    clipboard: &ClipboardBroker,
    stop: &CancellationToken,
) {
    loop {
        let outbound = tokio::select! {
            () = stop.cancelled() => return,
            outbound = terminal.next() => outbound,
        };
        let message = match outbound {
            Ok(Some(TabStreamMessage::Term(message))) => message,
            Ok(Some(TabStreamMessage::ClipboardCopy { text })) => {
                TermServerMessage::ClipboardCopy { text }
            }
            Ok(None) => return,
            Err(err) => {
                debug!(tab = %tab_id, error = &err as &dyn Error, "terminal daemon stream ended");
                return;
            }
        };
        if matches!(message, TermServerMessage::ClipboardCopy { .. }) {
            clipboard.clear_staged(tab_id, None);
        }
        let sent = tokio::select! {
            () = stop.cancelled() => return,
            sent = send_term_message(sink, &message) => sent,
        };
        if sent.is_err() {
            return;
        }
    }
}

async fn forward_client_message(
    terminal: &mut TabStreamWriter,
    daemon: &DaemonClient,
    tab_id: &TabId,
    message: TermClientMessage,
) -> Result<(), DaemonClientError> {
    match message {
        TermClientMessage::Input { data } => terminal.send_input(data.as_bytes()).await,
        TermClientMessage::Resize { cols, rows } => {
            terminal
                .send(&TabStreamInbound::Resize {
                    cols: cols.clamp(2, 500),
                    rows: rows.clamp(2, 200),
                })
                .await
        }
        TermClientMessage::Scroll { delta } => {
            if !daemon.supports(DaemonCapability::TabScroll) {
                debug!(
                    tab = %tab_id,
                    "ignoring terminal scroll because daemon does not support tab_scroll"
                );
                return Ok(());
            }
            terminal.send(&TabStreamInbound::Scroll { delta }).await
        }
    }
}

async fn send_term_message(
    sink: &mut SplitSink<WebSocket, Message>,
    message: &TermServerMessage,
) -> Result<(), ()> {
    let Ok(encoded) = serde_json::to_string(message) else {
        return Err(());
    };
    sink.send(Message::Text(encoded.into()))
        .await
        .map_err(|_| ())
}
