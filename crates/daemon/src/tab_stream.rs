// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;

use beamshift_contracts::TermServerMessage;
use beamshift_core::terminal::{TabId, TerminalBackend, TerminalSize};
use beamshift_daemon_protocol::frame::{FrameError, FrameReader, FrameWriter};
use beamshift_daemon_protocol::protocol::{SubscribeTabInit, TabStreamInbound, TabStreamOutbound};
use beamshift_pty::{ClipboardStoreUpdate, PtyError, PtyRuntime, TermSubscription};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, watch};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::error::pty_error_to_wire;

struct TabUpdates {
    term: broadcast::Receiver<TermServerMessage>,
    clipboard: watch::Receiver<Option<ClipboardStoreUpdate>>,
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

    let stop = CancellationToken::new();
    let inbound = async {
        let outcome = pump_inbound(pty, &tab_id, reader, &stop).await;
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
    stop: &CancellationToken,
) -> Result<(), FrameError> {
    loop {
        let inbound = tokio::select! {
            () = stop.cancelled() => return Ok(()),
            inbound = reader.read::<TabStreamInbound>() => inbound?,
        };
        match inbound {
            Some(message) => apply_inbound(pty, tab_id, message),
            None => return Ok(()),
        }
    }
}

async fn pump_outbound(
    pty: &PtyRuntime,
    tab_id: &TabId,
    mut updates: TabUpdates,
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
    updates: &mut TabUpdates,
) -> Option<TabStreamOutbound> {
    loop {
        tokio::select! {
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

fn apply_inbound(pty: &PtyRuntime, tab_id: &TabId, message: TabStreamInbound) {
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
        TabStreamInbound::Unknown => {
            debug!(tab = %tab_id, "ignoring unknown tab stream inbound message");
            return;
        }
    };
    if let Err(err) = outcome {
        warn!(tab = %tab_id, error = &err as &dyn Error, "failed to apply terminal input");
    }
}
