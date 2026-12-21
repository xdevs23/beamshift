// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::sync::{Arc, Mutex};

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use beamshift_actor::lock_unpoison;
use beamshift_contracts::{TermClientMessage, TermServerMessage};
use beamshift_core::terminal::{TabId, TabKind};
use beamshift_daemon_protocol::client::{
    DaemonClient, DaemonClientError, TabStreamMessage, TabStreamReader, TabStreamWriter,
    TabSubscription,
};
use beamshift_daemon_protocol::protocol::{DaemonCapability, TabStreamInbound};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::auth::AuthenticatedSession;
use crate::clipboard::ClipboardBroker;
use crate::routes::ServerContext;
use crate::session_sockets::{
    SessionSocketGuard, SocketPermissionCheck, register_and_verify_socket, wait_until_unix_millis,
};

#[derive(Default)]
struct DirectReplySlot {
    pending: Mutex<Option<TermServerMessage>>,
    notify: Notify,
}

impl DirectReplySlot {
    fn replace(&self, message: TermServerMessage) {
        *lock_unpoison(&self.pending) = Some(message);
        self.notify.notify_one();
    }

    async fn next(&self) -> TermServerMessage {
        loop {
            let notified = self.notify.notified();
            if let Some(message) = lock_unpoison(&self.pending).take() {
                return message;
            }
            notified.await;
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ClientForwardPlan {
    SendInput(Vec<u8>),
    SendInbound(TabStreamInbound),
    ReplyDirect(TermServerMessage),
    Ignore,
}

pub async fn upgrade(
    session: AuthenticatedSession,
    upgrade: WebSocketUpgrade,
    Path(tab_id): Path<String>,
    State(context): State<Arc<ServerContext>>,
) -> Response {
    let id = TabId::new(tab_id);
    let tab = match context.daemon.get_tab(&id).await {
        Ok(Some(tab)) => tab,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(err) => {
            warn!(tab = %id, error = &err as &dyn Error, "failed to look up terminal tab");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    if session.require_tab_access(&tab).is_err() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let required_check = SocketPermissionCheck::Tab {
        owner: tab.owner,
        is_local_shell: tab.kind == TabKind::Local,
    };
    let socket_guard =
        match register_and_verify_socket(&context, &session, required_check, true).await {
            Ok(guard) => guard,
            Err(rejection) => return rejection.into_response(),
        };
    let expires_at = session.session.effective_expires_at();
    match context.daemon.subscribe_tab(&id).await {
        Ok(Some(subscription)) => upgrade.on_upgrade(move |socket| {
            serve_terminal(socket, id, expires_at, socket_guard, subscription, context)
        }),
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
    expires_at: i64,
    socket_guard: SessionSocketGuard,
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

    let direct_replies = DirectReplySlot::default();
    let stop = socket_guard.token().child_token();
    let to_daemon = async {
        pump_browser_to_daemon(
            stream,
            writer,
            &context.daemon,
            &tab_id,
            &direct_replies,
            &stop,
        )
        .await;
        stop.cancel();
    };
    let to_browser = async {
        pump_daemon_to_browser(
            reader,
            &mut sink,
            &tab_id,
            &context.clipboard,
            &direct_replies,
            &stop,
        )
        .await;
        stop.cancel();
    };
    let expiry_watcher = async {
        tokio::select! {
            () = stop.cancelled() => {}
            () = wait_until_unix_millis(expires_at) => {
                stop.cancel();
            }
        }
    };
    let ((), (), ()) = tokio::join!(to_daemon, to_browser, expiry_watcher);

    if stop.is_cancelled()
        && let Err(error) = sink.send(Message::Close(None)).await
    {
        debug!(tab = %tab_id, %error, "failed to close terminal WebSocket");
    }
    drop(socket_guard);
}

async fn pump_browser_to_daemon(
    mut stream: SplitStream<WebSocket>,
    mut terminal: TabStreamWriter,
    daemon: &DaemonClient,
    tab_id: &TabId,
    direct_replies: &DirectReplySlot,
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
            sent = forward_client_message(&mut terminal, daemon, tab_id, direct_replies, message) => sent,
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
    direct_replies: &DirectReplySlot,
    stop: &CancellationToken,
) {
    loop {
        let message = tokio::select! {
            () = stop.cancelled() => return,
            reply = direct_replies.next() => reply,
            outbound = terminal.next() => match outbound {
                Ok(Some(TabStreamMessage::Term(message))) => message,
                Ok(Some(TabStreamMessage::ClipboardCopy { text })) => {
                    TermServerMessage::ClipboardCopy { text }
                }
                Ok(None) => return,
                Err(err) => {
                    debug!(tab = %tab_id, error = &err as &dyn Error, "terminal daemon stream ended");
                    return;
                }
            },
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

fn plan_client_message(
    message: TermClientMessage,
    supports_scroll: bool,
    supports_history_slice: bool,
) -> ClientForwardPlan {
    match message {
        TermClientMessage::Input { data } => ClientForwardPlan::SendInput(data.into_bytes()),
        TermClientMessage::Resize { cols, rows } => {
            ClientForwardPlan::SendInbound(TabStreamInbound::Resize {
                cols: cols.clamp(2, 500),
                rows: rows.clamp(2, 200),
            })
        }
        TermClientMessage::Scroll { delta } => {
            if supports_scroll {
                ClientForwardPlan::SendInbound(TabStreamInbound::Scroll { delta })
            } else {
                ClientForwardPlan::Ignore
            }
        }
        TermClientMessage::FetchHistoryLines {
            start_line,
            end_line,
        } => {
            if supports_history_slice {
                ClientForwardPlan::SendInbound(TabStreamInbound::FetchHistoryLines {
                    start_line,
                    end_line,
                })
            } else {
                ClientForwardPlan::ReplyDirect(TermServerMessage::HistoryLines {
                    start_line,
                    history_base: 0,
                    history_size: 0,
                    lines: Vec::new(),
                    has_more: false,
                    unavailable: true,
                })
            }
        }
    }
}

async fn forward_client_message(
    terminal: &mut TabStreamWriter,
    daemon: &DaemonClient,
    tab_id: &TabId,
    direct_replies: &DirectReplySlot,
    message: TermClientMessage,
) -> Result<(), DaemonClientError> {
    let plan = plan_client_message(
        message,
        daemon.supports(DaemonCapability::TabScroll),
        daemon.supports(DaemonCapability::TabHistorySlice),
    );
    match plan {
        ClientForwardPlan::SendInput(bytes) => terminal.send_input(&bytes).await,
        ClientForwardPlan::SendInbound(inbound) => terminal.send(&inbound).await,
        ClientForwardPlan::ReplyDirect(reply) => {
            debug!(
                tab = %tab_id,
                "returning unavailable history slice because daemon does not support tab_history_slice"
            );
            direct_replies.replace(reply);
            Ok(())
        }
        ClientForwardPlan::Ignore => {
            debug!(
                tab = %tab_id,
                "ignoring terminal scroll because daemon does not support tab_scroll"
            );
            Ok(())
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

#[cfg(test)]
mod tests {
    use beamshift_contracts::{TermClientMessage, TermServerMessage};
    use beamshift_daemon_protocol::protocol::TabStreamInbound;

    use super::{ClientForwardPlan, DirectReplySlot, plan_client_message};

    #[test]
    fn fetch_history_lines_returns_unavailable_reply_when_daemon_lacks_capability() {
        let plan = plan_client_message(
            TermClientMessage::FetchHistoryLines {
                start_line: 40,
                end_line: 80,
            },
            true,
            false,
        );
        assert_eq!(
            plan,
            ClientForwardPlan::ReplyDirect(TermServerMessage::HistoryLines {
                start_line: 40,
                history_base: 0,
                history_size: 0,
                lines: Vec::new(),
                has_more: false,
                unavailable: true,
            })
        );

        let supported = plan_client_message(
            TermClientMessage::FetchHistoryLines {
                start_line: 40,
                end_line: 80,
            },
            true,
            true,
        );
        assert_eq!(
            supported,
            ClientForwardPlan::SendInbound(TabStreamInbound::FetchHistoryLines {
                start_line: 40,
                end_line: 80,
            })
        );
    }

    #[tokio::test]
    async fn direct_reply_slot_delivers_latest_refusal_without_blocking() {
        let slot = DirectReplySlot::default();
        let refusal = TermServerMessage::HistoryLines {
            start_line: 5,
            history_base: 0,
            history_size: 0,
            lines: Vec::new(),
            has_more: false,
            unavailable: true,
        };
        slot.replace(refusal.clone());
        assert_eq!(slot.next().await, refusal);
    }
}
