// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use beamshift_core::terminal::TabId;
use tokio::sync::watch;
use tracing::warn;

// Product decision: forward at most 2 MiB of decoded OSC 52 text so one escape sequence cannot
// push an unbounded payload to every connected browser.
const MAX_OSC52_TEXT_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardStoreUpdate {
    pub seq: u64,
    pub text: Arc<str>,
}

pub(crate) fn publish_clipboard_store(
    tab_id: &TabId,
    latest: &watch::Sender<Option<ClipboardStoreUpdate>>,
    text: String,
) {
    if text.len() > MAX_OSC52_TEXT_BYTES {
        warn!(
            tab = %tab_id,
            bytes = text.len(),
            limit = MAX_OSC52_TEXT_BYTES,
            "dropping oversized OSC 52 clipboard write"
        );
        return;
    }
    latest.send_modify(|slot| {
        let seq = slot.as_ref().map_or(1, |previous| previous.seq + 1);
        *slot = Some(ClipboardStoreUpdate {
            seq,
            text: Arc::from(text),
        });
    });
}
