// SPDX-License-Identifier: AGPL-3.0-only

use super::model::DraftSnapshot;

pub const DRAFT_DEBOUNCE_MS: u64 = 250;
pub const DRAFT_MAX_WAIT_MS: u64 = 1_000;
pub const DRAFT_RETRY_DELAY_MS: u64 = 1_500;
pub const MAX_CONFLICT_RETRIES: u8 = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveTicket {
    pub target_gen: u64,
    pub op_gen: u64,
    pub save_gen: u64,
    pub payload: DraftSnapshot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftScheduleAction {
    CancelTimers,
    WaitForInFlight,
    ScheduleTimerMs(u64),
    FlushNow(SaveTicket),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveAckOutcome {
    Stale,
    Idle,
    NextSave(SaveTicket),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConflictResolution {
    Stale,
    Synced,
    AdoptRemote,
    DeferredWhileComposing,
    RetryLater(u64),
    RetryLocal {
        ticket: SaveTicket,
        reconciled_body: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandoffAction {
    None,
    ChainAfterInFlight(DraftSnapshot),
    SendNow {
        payload: DraftSnapshot,
        expected_revision: Option<i64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DictationBodyOutcome {
    pub body: String,
    pub has_unsent_local: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposingEndedOutcome {
    None,
    AppliedRemote,
    AppliedDictation(DictationBodyOutcome),
    DiscardSentDraft { revision: i64 },
    FlushLocal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteDraftOutcome {
    Applied,
    Deferred,
    Ignored,
    DiscardSentDraft { revision: i64 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DeferredRemote {
    Empty(Option<i64>),
    Snapshot(DraftSnapshot, Option<i64>),
}

impl DeferredRemote {
    pub(super) const fn revision(&self) -> Option<i64> {
        match self {
            Self::Empty(rev) | Self::Snapshot(_, rev) => *rev,
        }
    }
}
