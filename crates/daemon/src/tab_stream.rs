// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::sync::Mutex;

use beamshift_actor::lock_unpoison;
use beamshift_contracts::TermServerMessage;
use beamshift_core::terminal::{TabId, TerminalBackend, TerminalSize};
use beamshift_daemon_protocol::frame::{FrameError, FrameReader, FrameWriter, MAX_FRAME_BYTES};
use beamshift_daemon_protocol::protocol::{SubscribeTabInit, TabStreamInbound, TabStreamOutbound};
use beamshift_pty::{ClipboardStoreUpdate, PtyError, PtyRuntime, TermSubscription};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{Notify, broadcast, watch};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::error::pty_error_to_wire;

const MAX_HISTORY_SLICE_BYTES: usize = MAX_FRAME_BYTES / 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HistoryFetchRequest {
    start_line: u64,
    end_line: u64,
}

#[derive(Default)]
struct HistoryFetchSlot {
    pending: Mutex<Option<HistoryFetchRequest>>,
    notify: Notify,
}

impl HistoryFetchSlot {
    fn replace(&self, request: HistoryFetchRequest) {
        *lock_unpoison(&self.pending) = Some(request);
        self.notify.notify_one();
    }

    async fn next(&self) -> HistoryFetchRequest {
        loop {
            let notified = self.notify.notified();
            if let Some(request) = lock_unpoison(&self.pending).take() {
                return request;
            }
            notified.await;
        }
    }
}

struct TabUpdates<'a> {
    term: broadcast::Receiver<TermServerMessage>,
    clipboard: watch::Receiver<Option<ClipboardStoreUpdate>>,
    history_requests: &'a HistoryFetchSlot,
}

pub async fn serve(
    pty: &PtyRuntime,
    tab_id: TabId,
    reader: FrameReader<OwnedReadHalf>,
    mut writer: FrameWriter<OwnedWriteHalf>,
) -> Result<(), FrameError> {
    let subscription = match pty.subscribe(&tab_id) {
        Ok(subscription) => subscription,
        Err(PtyError::TabNotFound { .. }) => {
            return writer.write(&SubscribeTabInit::NotFound).await;
        }
        Err(err) => {
            warn!(tab = %tab_id, error = &err as &dyn Error, "failed to subscribe to terminal tab");
            return writer
                .write(&SubscribeTabInit::Error(pty_error_to_wire(&err)))
                .await;
        }
    };
    let TermSubscription {
        snapshot,
        updates,
        clipboard_stores,
    } = subscription;
    writer.write(&SubscribeTabInit::Ready { snapshot }).await?;

    let history_requests = HistoryFetchSlot::default();
    let stop = CancellationToken::new();
    let inbound = async {
        let outcome = pump_inbound(pty, &tab_id, reader, &history_requests, &stop).await;
        stop.cancel();
        outcome
    };
    let outbound = async {
        let outcome = pump_outbound(
            pty,
            &tab_id,
            TabUpdates {
                term: updates,
                clipboard: clipboard_stores,
                history_requests: &history_requests,
            },
            writer,
            &stop,
        )
        .await;
        stop.cancel();
        outcome
    };
    let (inbound, outbound) = tokio::join!(inbound, outbound);
    inbound.and(outbound)
}

async fn pump_inbound(
    pty: &PtyRuntime,
    tab_id: &TabId,
    mut reader: FrameReader<OwnedReadHalf>,
    history_requests: &HistoryFetchSlot,
    stop: &CancellationToken,
) -> Result<(), FrameError> {
    loop {
        let inbound = tokio::select! {
            () = stop.cancelled() => return Ok(()),
            inbound = reader.read::<TabStreamInbound>() => inbound?,
        };
        match inbound {
            Some(message) => apply_inbound(pty, tab_id, message, history_requests),
            None => return Ok(()),
        }
    }
}

async fn pump_outbound(
    pty: &PtyRuntime,
    tab_id: &TabId,
    mut updates: TabUpdates<'_>,
    mut writer: FrameWriter<OwnedWriteHalf>,
    stop: &CancellationToken,
) -> Result<(), FrameError> {
    loop {
        let outbound = tokio::select! {
            () = stop.cancelled() => return Ok(()),
            outbound = next_outbound(pty, tab_id, &mut updates) => outbound,
        };
        let Some(message) = outbound else {
            return Ok(());
        };
        tokio::select! {
            () = stop.cancelled() => return Ok(()),
            written = writer.write(&message) => written?,
        }
    }
}

async fn next_outbound(
    pty: &PtyRuntime,
    tab_id: &TabId,
    updates: &mut TabUpdates<'_>,
) -> Option<TabStreamOutbound> {
    loop {
        tokio::select! {
            request = updates.history_requests.next() => {
                match pty.fetch_history_lines(
                    tab_id,
                    request.start_line,
                    request.end_line,
                    MAX_HISTORY_SLICE_BYTES,
                ) {
                    Ok(reply) => return Some(TabStreamOutbound::Term(reply)),
                    Err(err) => {
                        warn!(tab = %tab_id, error = &err as &dyn Error, "failed to fetch terminal history slice");
                    }
                }
            }
            received = updates.term.recv() => match received {
                Ok(message) => return Some(TabStreamOutbound::Term(message)),
                Err(RecvError::Lagged(skipped)) => {
                    debug!(tab = %tab_id, skipped, "terminal subscriber lagged, resending the screen");
                    let fresh = pty.subscribe(tab_id).ok()?;
                    updates.term = fresh.updates;
                    return Some(TabStreamOutbound::Term(fresh.snapshot));
                }
                Err(RecvError::Closed) => return None,
            },
            stored = updates.clipboard.changed() => {
                stored.ok()?;
                let latest = updates.clipboard.borrow_and_update().clone();
                if let Some(update) = latest {
                    debug!(tab = %tab_id, seq = update.seq, "forwarding OSC 52 clipboard text");
                    return Some(TabStreamOutbound::ClipboardCopy {
                        text: String::from(&*update.text),
                    });
                }
            }
        }
    }
}

fn apply_inbound(
    pty: &PtyRuntime,
    tab_id: &TabId,
    message: TabStreamInbound,
    history_requests: &HistoryFetchSlot,
) {
    let outcome = match message {
        TabStreamInbound::Input { bytes } => pty.write_input(tab_id, &bytes),
        TabStreamInbound::Resize { cols, rows } => {
            let Some(size) = TerminalSize::new(cols, rows) else {
                debug!(tab = %tab_id, cols, rows, "ignoring empty terminal size");
                return;
            };
            pty.resize(tab_id, size)
        }
        TabStreamInbound::Scroll { delta } => pty.scroll(tab_id, delta),
        TabStreamInbound::FetchHistoryLines {
            start_line,
            end_line,
        } => {
            history_requests.replace(HistoryFetchRequest {
                start_line,
                end_line,
            });
            return;
        }
        TabStreamInbound::Unknown => {
            debug!(tab = %tab_id, "ignoring unknown tab stream inbound message");
            return;
        }
    };
    if let Err(err) = outcome {
        warn!(tab = %tab_id, error = &err as &dyn Error, "failed to apply terminal input");
    }
}

#[cfg(test)]
mod tests {
    use super::{HistoryFetchRequest, HistoryFetchSlot};

    #[tokio::test]
    async fn history_fetch_slot_keeps_only_latest_request_without_blocking() {
        let slot = HistoryFetchSlot::default();
        slot.replace(HistoryFetchRequest {
            start_line: 1,
            end_line: 5,
        });
        slot.replace(HistoryFetchRequest {
            start_line: 10,
            end_line: 20,
        });
        assert_eq!(
            slot.next().await,
            HistoryFetchRequest {
                start_line: 10,
                end_line: 20,
            }
        );
    }
}
