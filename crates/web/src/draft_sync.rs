// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::task::{Poll, Waker};

use beamshift_contracts::{
    DraftScopeKindWire, ManagerAttachmentUploadResponse, PutServerDraftRequest,
    ServerDraftConflictResponse, ServerDraftDto, ServerDraftQuoteDto,
};
use leptos::html::{Div, Textarea};
use leptos::prelude::*;
use serde::Deserialize;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::spawn_local;
use web_sys::{
    Event, EventTarget, HtmlElement, HtmlTextAreaElement, KeyboardEvent, ResizeObserver, Storage,
    Window,
};

use crate::api::{self, ClientApiError, PutServerDraftOutcome};
use crate::chat_role::ChatSurfaceRole;
use crate::client_state::PersistedStagedAttachment;

pub const DRAFT_DEBOUNCE_MS: u64 = 250;
pub const DRAFT_MAX_WAIT_MS: u64 = 1_000;
const DRAFT_RETRY_DELAY_MS: u64 = 1_500;
const MAX_CONFLICT_RETRIES: u8 = 2;

#[derive(Clone, Copy)]
pub struct DraftsRevs {
    pub manager: ReadSignal<u64>,
    pub coding: ReadSignal<u64>,
    pub board: ReadSignal<u64>,
}

impl DraftsRevs {
    #[must_use]
    pub const fn signal_for_scope(self, scope: DraftScopeKindWire) -> Option<ReadSignal<u64>> {
        match scope {
            DraftScopeKindWire::ManagerChat => Some(self.manager),
            DraftScopeKindWire::CodingChat | DraftScopeKindWire::ScratchChat => Some(self.coding),
            DraftScopeKindWire::BoardTask | DraftScopeKindWire::BoardComment => Some(self.board),
            DraftScopeKindWire::Unknown => None,
        }
    }
}

#[derive(Clone, Copy)]
pub struct DraftToastCtx(pub Callback<(String, bool)>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DraftSyncTone {
    Synced,
    Unsynced,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftSyncRun {
    pub tone: DraftSyncTone,
    pub text: String,
}

#[must_use]
pub fn compute_draft_sync_runs(synced: &str, local: &str) -> Vec<DraftSyncRun> {
    if local.is_empty() {
        return Vec::new();
    }
    if synced == local {
        return vec![DraftSyncRun {
            tone: DraftSyncTone::Synced,
            text: local.to_owned(),
        }];
    }

    let mut prefix_bytes = 0_usize;
    for (s_ch, l_ch) in synced.chars().zip(local.chars()) {
        if s_ch != l_ch {
            break;
        }
        prefix_bytes += l_ch.len_utf8();
    }

    let synced_rem = &synced[prefix_bytes..];
    let local_rem = &local[prefix_bytes..];

    let mut suffix_bytes = 0_usize;
    for (s_ch, l_ch) in synced_rem.chars().rev().zip(local_rem.chars().rev()) {
        if s_ch != l_ch {
            break;
        }
        suffix_bytes += l_ch.len_utf8();
    }

    let mid_end = local.len().saturating_sub(suffix_bytes);
    if prefix_bytes >= mid_end {
        return vec![DraftSyncRun {
            tone: DraftSyncTone::Synced,
            text: local.to_owned(),
        }];
    }

    let mut runs = Vec::with_capacity(3);
    if prefix_bytes > 0 {
        runs.push(DraftSyncRun {
            tone: DraftSyncTone::Synced,
            text: local[..prefix_bytes].to_owned(),
        });
    }
    runs.push(DraftSyncRun {
        tone: DraftSyncTone::Unsynced,
        text: local[prefix_bytes..mid_end].to_owned(),
    });
    if mid_end < local.len() {
        runs.push(DraftSyncRun {
            tone: DraftSyncTone::Synced,
            text: local[mid_end..].to_owned(),
        });
    }
    runs
}

#[must_use]
pub fn has_unsynced_text(synced: &str, local: &str) -> bool {
    compute_draft_sync_runs(synced, local)
        .iter()
        .any(|run| run.tone == DraftSyncTone::Unsynced)
}

#[must_use]
pub fn should_render_body_mirror(is_composing: bool, synced: &str, local: &str) -> bool {
    !is_composing && has_unsynced_text(synced, local)
}

#[must_use]
pub fn reconcile_dictation_with_unsent_local(base: &str, local: &str, server: &str) -> String {
    if local == base || local == server {
        return server.to_owned();
    }
    let (s_start, s_end, s_ins) = single_edit_span(base, server);
    let (l_start, l_end, l_ins) = single_edit_span(base, local);
    if s_start == s_end {
        let insert_at = if s_start <= l_start {
            s_start
        } else if s_start >= l_end {
            s_start
                .saturating_sub(l_end.saturating_sub(l_start))
                .saturating_add(l_ins.len())
        } else {
            l_start.saturating_add(l_ins.len())
        };
        let clamped = clamp_char_boundary(local, insert_at);
        let mut merged = String::with_capacity(local.len() + s_ins.len());
        merged.push_str(&local[..clamped]);
        merged.push_str(s_ins);
        merged.push_str(&local[clamped..]);
        return merged;
    }
    local.to_owned()
}

fn single_edit_span<'a>(before: &str, after: &'a str) -> (usize, usize, &'a str) {
    let mut prefix = 0_usize;
    for (b_ch, a_ch) in before.chars().zip(after.chars()) {
        if b_ch != a_ch {
            break;
        }
        prefix += b_ch.len_utf8();
    }
    let before_rem = &before[prefix..];
    let after_rem = &after[prefix..];
    let mut suffix = 0_usize;
    for (b_ch, a_ch) in before_rem.chars().rev().zip(after_rem.chars().rev()) {
        if b_ch != a_ch {
            break;
        }
        suffix += b_ch.len_utf8();
    }
    let before_end = before.len().saturating_sub(suffix);
    let after_end = after.len().saturating_sub(suffix);
    (prefix, before_end, &after[prefix..after_end])
}

fn clamp_char_boundary(text: &str, index: usize) -> usize {
    let mut pos = index.min(text.len());
    while pos > 0 && !text.is_char_boundary(pos) {
        pos -= 1;
    }
    pos
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DraftSnapshot {
    pub body: String,
    pub title: Option<String>,
    pub attachment_ids: Vec<String>,
    pub quotes: Vec<ServerDraftQuoteDto>,
}

impl DraftSnapshot {
    #[must_use]
    pub fn from_dto(dto: &ServerDraftDto) -> Self {
        Self {
            body: dto.body.clone(),
            title: dto
                .title
                .as_deref()
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
            attachment_ids: dto.attachment_ids.clone(),
            quotes: dto.quotes.clone(),
        }
    }

    #[must_use]
    pub fn normalized(mut self) -> Self {
        if self.title.as_deref().is_some_and(str::is_empty) {
            self.title = None;
        }
        self
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.body.is_empty()
            && self.title.as_deref().is_none_or(str::is_empty)
            && self.attachment_ids.is_empty()
            && self.quotes.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BoardTaskDraftField {
    Title,
    Description,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DraftSyncTarget {
    pub project_id: Option<String>,
    pub scope_kind: DraftScopeKindWire,
    pub target_id: String,
}

impl DraftSyncTarget {
    #[must_use]
    pub fn new(
        project_id: impl Into<String>,
        scope_kind: DraftScopeKindWire,
        target_id: impl Into<String>,
    ) -> Self {
        Self {
            project_id: Some(project_id.into()),
            scope_kind,
            target_id: target_id.into(),
        }
    }

    #[must_use]
    pub fn for_scratch_chat(conversation_id: Option<i64>) -> Self {
        Self {
            project_id: None,
            scope_kind: DraftScopeKindWire::ScratchChat,
            target_id: chat_draft_target_id(conversation_id),
        }
    }

    #[must_use]
    pub fn for_chat(
        role: ChatSurfaceRole,
        project_id: Option<&str>,
        conversation_id: Option<i64>,
    ) -> Self {
        match role {
            ChatSurfaceRole::ScratchSession => Self::for_scratch_chat(conversation_id),
            ChatSurfaceRole::Manager | ChatSurfaceRole::CodingSession => Self {
                project_id: project_id.map(str::to_owned),
                scope_kind: chat_draft_scope(role),
                target_id: chat_draft_target_id(conversation_id),
            },
        }
    }

    #[must_use]
    pub fn is_valid(&self) -> bool {
        if self.target_id.is_empty() {
            return false;
        }
        if self.scope_kind == DraftScopeKindWire::ScratchChat {
            self.project_id.is_none()
        } else {
            self.project_id
                .as_deref()
                .is_some_and(|pid| !pid.is_empty())
        }
    }

    #[must_use]
    pub fn for_board_comment(
        project_id: &str,
        task_id: i64,
        parent_comment_id: Option<i64>,
    ) -> Self {
        let target_id = match parent_comment_id {
            Some(parent_id) => format!("task:{task_id}:reply:{parent_id}"),
            None => format!("task:{task_id}"),
        };
        Self::new(project_id, DraftScopeKindWire::BoardComment, target_id)
    }

    #[must_use]
    pub fn for_board_task_field(
        project_id: &str,
        task_id: i64,
        field: BoardTaskDraftField,
    ) -> Self {
        let suffix = match field {
            BoardTaskDraftField::Title => "title",
            BoardTaskDraftField::Description => "description",
        };
        Self::new(
            project_id,
            DraftScopeKindWire::BoardTask,
            format!("task:{task_id}:{suffix}"),
        )
    }

    #[must_use]
    pub fn for_board_milestone(project_id: &str, milestone_id: Option<i64>) -> Self {
        let target_id = match milestone_id {
            Some(id) => format!("milestone:{id}"),
            None => String::from("milestone:new"),
        };
        Self::new(project_id, DraftScopeKindWire::BoardTask, target_id)
    }
}

#[must_use]
pub const fn chat_draft_scope(role: ChatSurfaceRole) -> DraftScopeKindWire {
    match role {
        ChatSurfaceRole::Manager => DraftScopeKindWire::ManagerChat,
        ChatSurfaceRole::CodingSession => DraftScopeKindWire::CodingChat,
        ChatSurfaceRole::ScratchSession => DraftScopeKindWire::ScratchChat,
    }
}

#[must_use]
pub fn chat_draft_target_id(conversation_id: Option<i64>) -> String {
    match conversation_id {
        Some(id) => id.to_string(),
        None => String::from("new"),
    }
}

#[must_use]
pub fn quotes_to_dtos(quotes: &[String]) -> Vec<ServerDraftQuoteDto> {
    quotes
        .iter()
        .enumerate()
        .filter(|(_, text)| !text.is_empty())
        .map(|(idx, text)| ServerDraftQuoteDto {
            quote_id: format!("q{idx}"),
            label: String::new(),
            text: text.clone(),
        })
        .collect()
}

#[must_use]
pub fn dtos_to_quotes(quotes: &[ServerDraftQuoteDto]) -> Vec<String> {
    quotes
        .iter()
        .filter(|quote| !quote.text.is_empty())
        .map(|quote| quote.text.clone())
        .collect()
}

#[must_use]
pub fn merge_draft_snapshots(
    existing: &DraftSnapshot,
    incoming: &DraftSnapshot,
    prepend_body: bool,
) -> DraftSnapshot {
    let body = match (
        incoming.body.trim().is_empty(),
        existing.body.trim().is_empty(),
    ) {
        (true, true) => String::new(),
        (false, true) => incoming.body.clone(),
        (true, false) => existing.body.clone(),
        (false, false) => {
            if incoming.body == existing.body {
                existing.body.clone()
            } else if prepend_body {
                format!("{}\n\n{}", incoming.body, existing.body)
            } else {
                format!("{}\n\n{}", existing.body, incoming.body)
            }
        }
    };
    let title = incoming
        .title
        .as_deref()
        .filter(|t| !t.is_empty())
        .or_else(|| existing.title.as_deref().filter(|t| !t.is_empty()))
        .map(str::to_owned);

    let mut attachment_ids =
        Vec::with_capacity(incoming.attachment_ids.len() + existing.attachment_ids.len());
    let mut seen_att = HashSet::new();
    for id in incoming
        .attachment_ids
        .iter()
        .chain(existing.attachment_ids.iter())
    {
        if !id.is_empty() && seen_att.insert(id.clone()) {
            attachment_ids.push(id.clone());
        }
    }

    let mut quote_texts = Vec::with_capacity(incoming.quotes.len() + existing.quotes.len());
    let mut seen_quotes = HashSet::new();
    for quote in incoming.quotes.iter().chain(existing.quotes.iter()) {
        if !quote.text.is_empty() && seen_quotes.insert(quote.text.clone()) {
            quote_texts.push(quote.text.clone());
        }
    }

    DraftSnapshot {
        body,
        title,
        attachment_ids,
        quotes: quotes_to_dtos(&quote_texts),
    }
    .normalized()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftScheduleAction {
    CancelTimers,
    WaitForInFlight,
    ScheduleTimerMs(u64),
    FlushNow(DraftSnapshot),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConflictResolution {
    Synced,
    AdoptRemote,
    RetryLocal(DraftSnapshot),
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
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DeferredRemote {
    Empty(Option<i64>),
    Snapshot(DraftSnapshot, Option<i64>),
}

#[must_use]
#[derive(Debug)]
pub struct SendClearToken {
    target_epoch: u64,
}

impl SendClearToken {
    const fn into_target_epoch(self) -> u64 {
        self.target_epoch
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DraftSyncMachine {
    local: DraftSnapshot,
    synced: DraftSnapshot,
    synced_revision: Option<i64>,
    in_flight: Option<DraftSnapshot>,
    dirty_since_ms: Option<u64>,
    last_edit_ms: Option<u64>,
    is_composing: bool,
    initialized: bool,
    deferred_remote: Option<DeferredRemote>,
    deferred_dictation: Option<(String, i64)>,
    target_epoch: u64,
    cleared_through_revision: Option<i64>,
    pending_send_clears: u32,
    withheld_remote: bool,
}

impl DraftSyncMachine {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        *self = Self {
            target_epoch: self.target_epoch.wrapping_add(1),
            ..Self::default()
        };
    }

    #[must_use]
    pub const fn local(&self) -> &DraftSnapshot {
        &self.local
    }

    #[must_use]
    pub const fn synced(&self) -> &DraftSnapshot {
        &self.synced
    }

    #[must_use]
    pub const fn synced_revision(&self) -> Option<i64> {
        self.synced_revision
    }

    #[must_use]
    pub fn expected_revision(&self) -> i64 {
        self.synced_revision.unwrap_or(0)
    }

    #[must_use]
    pub const fn is_in_flight(&self) -> bool {
        self.in_flight.is_some()
    }

    #[must_use]
    pub fn has_unsynced_changes(&self) -> bool {
        self.local != self.synced
    }

    pub fn set_composing(&mut self, composing: bool) -> ComposingEndedOutcome {
        self.is_composing = composing;
        if composing {
            return ComposingEndedOutcome::None;
        }
        if let Some((body, rev)) = self.deferred_dictation.take() {
            self.deferred_remote = None;
            if let Some(outcome) = self.apply_server_dictation_body(body, rev) {
                return ComposingEndedOutcome::AppliedDictation(outcome);
            }
        }
        if let Some(deferred) = self.deferred_remote.take() {
            let applied = match deferred {
                DeferredRemote::Snapshot(snap, rev) => self.apply_remote_snapshot(Some(&snap), rev),
                DeferredRemote::Empty(rev) => self.apply_remote_snapshot(None, rev),
            };
            if applied {
                return ComposingEndedOutcome::AppliedRemote;
            }
        }
        ComposingEndedOutcome::None
    }

    pub fn record_local_edit(&mut self, next: DraftSnapshot, now_ms: u64) -> DraftScheduleAction {
        self.local = next.normalized();
        if self.local == self.synced {
            self.dirty_since_ms = None;
            self.last_edit_ms = None;
            return if self.in_flight.is_some() {
                DraftScheduleAction::WaitForInFlight
            } else {
                DraftScheduleAction::CancelTimers
            };
        }
        if self.in_flight.is_some() {
            if self.dirty_since_ms.is_none() {
                self.dirty_since_ms = Some(now_ms);
            }
            self.last_edit_ms = Some(now_ms);
            return DraftScheduleAction::WaitForInFlight;
        }
        let dirty_since = *self.dirty_since_ms.get_or_insert(now_ms);
        self.last_edit_ms = Some(now_ms);
        let elapsed = now_ms.saturating_sub(dirty_since);
        if elapsed >= DRAFT_MAX_WAIT_MS {
            self.dirty_since_ms = None;
            self.last_edit_ms = None;
            let payload = self.local.clone();
            self.in_flight = Some(payload.clone());
            return DraftScheduleAction::FlushNow(payload);
        }
        let remaining_max = DRAFT_MAX_WAIT_MS.saturating_sub(elapsed);
        DraftScheduleAction::ScheduleTimerMs(DRAFT_DEBOUNCE_MS.min(remaining_max).max(1))
    }

    pub fn on_timer_fired(&mut self) -> Option<DraftSnapshot> {
        if self.in_flight.is_some() || self.local == self.synced {
            return None;
        }
        self.dirty_since_ms = None;
        self.last_edit_ms = None;
        let payload = self.local.clone();
        self.in_flight = Some(payload.clone());
        Some(payload)
    }

    pub fn flush_now(&mut self) -> Option<DraftSnapshot> {
        self.on_timer_fired()
    }

    #[must_use]
    pub fn plan_handoff(&self) -> HandoffAction {
        if self.local == self.synced {
            return HandoffAction::None;
        }
        if let Some(in_flight) = &self.in_flight {
            if &self.local != in_flight {
                return HandoffAction::ChainAfterInFlight(self.local.clone());
            }
            return HandoffAction::None;
        }
        HandoffAction::SendNow {
            payload: self.local.clone(),
            expected_revision: Some(self.expected_revision()),
        }
    }

    pub fn on_save_ack(
        &mut self,
        sent: &DraftSnapshot,
        server_revision: Option<i64>,
    ) -> Option<DraftSnapshot> {
        self.in_flight = None;
        let stale_ack = self.initialized
            && self.synced_revision.is_some_and(|current_rev| {
                server_revision.is_some_and(|ack_rev| ack_rev < current_rev)
            });
        let normalized_sent = sent.clone().normalized();
        if stale_ack {
            self.synced.title = normalized_sent.title;
            self.synced.attachment_ids = normalized_sent.attachment_ids;
            self.synced.quotes = normalized_sent.quotes;
        } else {
            self.synced = normalized_sent;
            if server_revision.is_some() {
                self.synced_revision = server_revision;
            }
            self.initialized = true;
        }
        if self.local != self.synced {
            self.dirty_since_ms = None;
            self.last_edit_ms = None;
            let next = self.local.clone();
            self.in_flight = Some(next.clone());
            return Some(next);
        }
        self.dirty_since_ms = None;
        self.last_edit_ms = None;
        None
    }

    pub fn on_save_conflict(
        &mut self,
        server_snapshot: Option<&DraftSnapshot>,
        server_revision: Option<i64>,
        allow_retry: bool,
    ) -> ConflictResolution {
        self.in_flight = None;
        if server_revision.is_some() {
            self.synced_revision = server_revision;
        }
        self.initialized = true;
        let superseded = self.withhold_if_superseded_by_send(server_revision);
        match server_snapshot.filter(|_| !superseded) {
            None => {
                self.synced = DraftSnapshot::default();
                if self.local != self.synced && allow_retry {
                    let next = self.local.clone();
                    self.in_flight = Some(next.clone());
                    ConflictResolution::RetryLocal(next)
                } else {
                    ConflictResolution::Synced
                }
            }
            Some(remote) => {
                let normalized = remote.clone().normalized();
                self.synced = normalized.clone();
                if self.local.is_empty() || self.local == normalized {
                    self.local = normalized;
                    self.dirty_since_ms = None;
                    self.last_edit_ms = None;
                    ConflictResolution::AdoptRemote
                } else if allow_retry {
                    let next = self.local.clone();
                    self.in_flight = Some(next.clone());
                    ConflictResolution::RetryLocal(next)
                } else {
                    ConflictResolution::Synced
                }
            }
        }
    }

    pub fn apply_server_dictation_body(
        &mut self,
        body: String,
        revision: i64,
    ) -> Option<DictationBodyOutcome> {
        if self.initialized
            && self
                .synced_revision
                .is_some_and(|current_rev| revision < current_rev)
        {
            return None;
        }
        if self.is_composing {
            self.deferred_dictation = Some((body, revision));
            return None;
        }
        let reconciled =
            reconcile_dictation_with_unsent_local(&self.synced.body, &self.local.body, &body);
        self.synced.body = body;
        self.local.body.clone_from(&reconciled);
        self.synced_revision = Some(revision);
        self.initialized = true;
        let has_unsent_local = self.local != self.synced;
        if !has_unsent_local {
            self.dirty_since_ms = None;
            self.last_edit_ms = None;
        }
        Some(DictationBodyOutcome {
            body: reconciled,
            has_unsent_local,
        })
    }

    pub fn on_save_error(&mut self, now_ms: u64, permanent: bool) -> Option<u64> {
        self.in_flight = None;
        if permanent || self.local == self.synced {
            self.dirty_since_ms = None;
            self.last_edit_ms = None;
            None
        } else {
            self.dirty_since_ms = Some(now_ms);
            self.last_edit_ms = Some(now_ms);
            Some(DRAFT_RETRY_DELAY_MS)
        }
    }

    pub fn apply_remote_snapshot(
        &mut self,
        remote: Option<&DraftSnapshot>,
        revision: Option<i64>,
    ) -> bool {
        if self.is_composing {
            self.deferred_remote = Some(match remote {
                Some(snap) => DeferredRemote::Snapshot(snap.clone(), revision),
                None => DeferredRemote::Empty(revision),
            });
            return false;
        }
        if self.in_flight.is_some() || self.local != self.synced {
            return false;
        }
        if let Some(snapshot) = remote {
            let normalized = snapshot.clone().normalized();
            if !normalized.is_empty() && self.withhold_if_superseded_by_send(revision) {
                return false;
            }
            if self.initialized
                && let (Some(current_rev), Some(incoming_rev)) = (self.synced_revision, revision)
            {
                if incoming_rev < current_rev {
                    return false;
                }
                if incoming_rev == current_rev && self.synced == normalized {
                    return false;
                }
            }
            self.synced = normalized.clone();
            self.local = normalized;
            if revision.is_some() {
                self.synced_revision = revision;
            }
            self.initialized = true;
            true
        } else {
            if revision.is_some()
                && self
                    .synced_revision
                    .is_none_or(|cur| revision.is_some_and(|incoming| incoming >= cur))
            {
                self.synced_revision = revision;
            }
            if !self.initialized {
                self.initialized = true;
                return false;
            }
            if self.synced.is_empty() {
                return false;
            }
            self.synced = DraftSnapshot::default();
            self.local = DraftSnapshot::default();
            true
        }
    }

    pub fn mark_initialized_empty(&mut self, revision: Option<i64>) {
        if revision.is_some()
            && self
                .synced_revision
                .is_none_or(|cur| revision.is_some_and(|incoming| incoming >= cur))
        {
            self.synced_revision = revision;
        }
        self.initialized = true;
    }

    fn withhold_if_superseded_by_send(&mut self, revision: Option<i64>) -> bool {
        if self.pending_send_clears > 0 {
            self.withheld_remote = true;
            return true;
        }
        revision
            .zip(self.cleared_through_revision)
            .is_some_and(|(incoming, cleared)| incoming <= cleared)
    }

    pub fn begin_send_clear(&mut self) -> SendClearToken {
        self.mark_cleared();
        self.track_pending_clear()
    }

    pub fn track_pending_clear(&mut self) -> SendClearToken {
        self.pending_send_clears = self.pending_send_clears.saturating_add(1);
        SendClearToken {
            target_epoch: self.target_epoch,
        }
    }

    pub fn finish_send_clear(
        &mut self,
        token: SendClearToken,
        cleared_revision: Option<i64>,
    ) -> bool {
        if token.into_target_epoch() != self.target_epoch {
            return false;
        }
        self.cleared_through_revision = self.cleared_through_revision.max(cleared_revision);
        self.pending_send_clears = self.pending_send_clears.saturating_sub(1);
        self.pending_send_clears == 0 && std::mem::take(&mut self.withheld_remote)
    }

    pub fn mark_cleared(&mut self) {
        self.cleared_through_revision = self.cleared_through_revision.max(self.synced_revision);
        self.local = DraftSnapshot::default();
        self.synced = DraftSnapshot::default();
        self.in_flight = None;
        self.dirty_since_ms = None;
        self.last_edit_ms = None;
        self.deferred_remote = None;
        self.deferred_dictation = None;
        self.initialized = true;
    }
}

struct PendingDraftTimer {
    window: Window,
    id: i32,
    closure: Closure<dyn FnMut()>,
}

impl PendingDraftTimer {
    fn cancel(self) {
        self.window.clear_timeout_with_handle(self.id);
        drop(self.closure);
    }
}

struct DraftDebounceTimer {
    pending: Option<PendingDraftTimer>,
}

impl DraftDebounceTimer {
    const fn new() -> Self {
        Self { pending: None }
    }

    fn cancel(&mut self) {
        if let Some(active) = self.pending.take() {
            active.cancel();
        }
    }

    fn arm(&mut self, delay_ms: u64, on_fire: impl FnOnce() + 'static) {
        self.cancel();
        let Some(window) = web_sys::window() else {
            return;
        };
        let mut on_fire = Some(on_fire);
        let closure = Closure::<dyn FnMut()>::new(move || {
            if let Some(callback) = on_fire.take() {
                callback();
            }
        });
        let timeout_ms = i32::try_from(delay_ms).unwrap_or(i32::MAX);
        match window.set_timeout_with_callback_and_timeout_and_arguments_0(
            closure.as_ref().unchecked_ref(),
            timeout_ms,
        ) {
            Ok(id) => {
                self.pending = Some(PendingDraftTimer {
                    window,
                    id,
                    closure,
                });
            }
            Err(err) => web_sys::console::warn_2(&"draft sync timer failed".into(), &err),
        }
    }
}

impl Drop for DraftDebounceTimer {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn now_millis_monotonic() -> u64 {
    let raw = web_sys::window()
        .and_then(|window| window.performance())
        .map_or(0.0, |perf| perf.now());
    if raw.is_finite() && raw >= 0.0 {
        crate::float_convert::float_to_u64(raw)
    } else {
        0
    }
}

type DirtyFlusherFn = Rc<dyn Fn() -> Option<(DraftSyncTarget, DraftSnapshot, Option<i64>)>>;

struct UnloadFlushRegistry {
    next_id: u64,
    flushers: HashMap<u64, DirtyFlusherFn>,
    listeners: Vec<UnloadListener>,
}

impl UnloadFlushRegistry {
    fn new() -> Self {
        Self {
            next_id: 0,
            flushers: HashMap::new(),
            listeners: Vec::new(),
        }
    }
}

struct UnloadListener {
    target: EventTarget,
    event_name: &'static str,
    callback: Closure<dyn FnMut(Event)>,
}

impl Drop for UnloadListener {
    fn drop(&mut self) {
        drop(self.target.remove_event_listener_with_callback(
            self.event_name,
            self.callback.as_ref().unchecked_ref(),
        ));
    }
}

thread_local! {
    static UNLOAD_REGISTRY: RefCell<UnloadFlushRegistry> = RefCell::new(UnloadFlushRegistry::new());
}

fn register_dirty_flusher(flusher: DirtyFlusherFn) -> u64 {
    UNLOAD_REGISTRY.with(|cell| {
        let mut reg = cell.borrow_mut();
        reg.next_id = reg.next_id.wrapping_add(1);
        let id = reg.next_id;
        drop(reg.flushers.insert(id, flusher));
        id
    })
}

fn unregister_dirty_flusher(id: u64) {
    UNLOAD_REGISTRY.with(|cell| {
        drop(cell.borrow_mut().flushers.remove(&id));
    });
}

pub fn install_unload_flush_listeners() {
    let already_installed = UNLOAD_REGISTRY.with(|cell| !cell.borrow().listeners.is_empty());
    if already_installed {
        return;
    }
    let Some(window) = web_sys::window() else {
        return;
    };
    let mut attached = Vec::new();
    let win_target: EventTarget = window.clone().into();
    let on_pagehide = Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
        flush_all_dirty_keepalive();
    });
    if win_target
        .add_event_listener_with_callback("pagehide", on_pagehide.as_ref().unchecked_ref())
        .is_ok()
    {
        attached.push(UnloadListener {
            target: win_target,
            event_name: "pagehide",
            callback: on_pagehide,
        });
    }
    if let Some(document) = window.document() {
        let vis_doc = document.clone();
        let on_vis = Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
            if vis_doc.hidden() {
                flush_all_dirty_keepalive();
            }
        });
        let doc_target: EventTarget = document.into();
        if doc_target
            .add_event_listener_with_callback("visibilitychange", on_vis.as_ref().unchecked_ref())
            .is_ok()
        {
            attached.push(UnloadListener {
                target: doc_target,
                event_name: "visibilitychange",
                callback: on_vis,
            });
        }
    }
    UNLOAD_REGISTRY.with(|cell| {
        let mut reg = cell.borrow_mut();
        reg.listeners.extend(attached);
    });
}

pub fn flush_all_dirty_keepalive() {
    let flushers: Vec<DirtyFlusherFn> =
        UNLOAD_REGISTRY.with(|cell| cell.borrow().flushers.values().cloned().collect());
    for flusher in flushers {
        if let Some((target, snapshot, expected_revision)) = flusher() {
            let normalized = snapshot.normalized();
            let request = PutServerDraftRequest {
                scope_kind: target.scope_kind,
                target_id: target.target_id,
                body: normalized.body,
                title: normalized.title,
                attachment_ids: normalized.attachment_ids,
                quotes: normalized.quotes,
                expected_revision,
            };
            api::put_server_draft_keepalive(target.project_id.as_deref(), &request);
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct LegacyChatDraftExtras {
    #[serde(default)]
    quotes: Vec<String>,
    #[serde(default)]
    attachments: Vec<PersistedStagedAttachment>,
}

fn legacy_local_storage_keys(target: &DraftSyncTarget) -> Option<(String, String)> {
    let prefix = match target.scope_kind {
        DraftScopeKindWire::ManagerChat => "beamshift:manager-draft:",
        DraftScopeKindWire::CodingChat => "beamshift:session-draft:",
        DraftScopeKindWire::ScratchChat
        | DraftScopeKindWire::BoardTask
        | DraftScopeKindWire::BoardComment
        | DraftScopeKindWire::Unknown => return None,
    };
    let project_id = target.project_id.as_deref()?;
    let text_key = format!("{prefix}{project_id}:{}", target.target_id);
    let extras_key = format!("{text_key}:extras");
    Some((text_key, extras_key))
}

fn browser_local_storage() -> Option<Storage> {
    web_sys::window().and_then(|window| window.local_storage().ok().flatten())
}

#[must_use]
pub fn decode_legacy_local_draft(
    raw_text: Option<&str>,
    raw_extras: Option<&str>,
) -> Option<DraftSnapshot> {
    let body = raw_text.unwrap_or_default().to_owned();
    let extras = raw_extras
        .and_then(|json| serde_json::from_str::<LegacyChatDraftExtras>(json).ok())
        .unwrap_or_default();
    let mut quotes = Vec::new();
    let mut seen_quotes = HashSet::new();
    for quote in extras.quotes {
        if !quote.is_empty() && seen_quotes.insert(quote.clone()) {
            quotes.push(quote);
        }
    }
    let mut attachment_ids = Vec::new();
    let mut seen_atts = HashSet::new();
    for att in extras.attachments {
        if att.is_valid() && seen_atts.insert(att.server_id.clone()) {
            attachment_ids.push(att.server_id);
        }
    }
    let snap = DraftSnapshot {
        body,
        title: None,
        attachment_ids,
        quotes: quotes_to_dtos(&quotes),
    }
    .normalized();
    (!snap.is_empty()).then_some(snap)
}

fn read_legacy_local_draft(target: &DraftSyncTarget) -> Option<DraftSnapshot> {
    let (text_key, extras_key) = legacy_local_storage_keys(target)?;
    let storage = browser_local_storage()?;
    let raw_text = storage.get_item(&text_key).ok().flatten();
    let raw_extras = storage.get_item(&extras_key).ok().flatten();
    decode_legacy_local_draft(raw_text.as_deref(), raw_extras.as_deref())
}

fn remove_legacy_local_draft(target: &DraftSyncTarget) {
    let Some((text_key, extras_key)) = legacy_local_storage_keys(target) else {
        return;
    };
    let Some(storage) = browser_local_storage() else {
        return;
    };
    drop(storage.remove_item(&text_key));
    drop(storage.remove_item(&extras_key));
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteDraftUpdate {
    pub snapshot: DraftSnapshot,
    pub attachments: Vec<ManagerAttachmentUploadResponse>,
    pub updated_at: i64,
}

#[derive(Default)]
struct InFlightControl {
    handoff: Option<DraftSnapshot>,
    cleared_by_send: Option<SendClearToken>,
}

type RemoteHookFn = Rc<dyn Fn(Option<RemoteDraftUpdate>)>;
type DeferredDictationHookFn = Rc<dyn Fn(String)>;

#[derive(Clone, Copy)]
pub struct DraftSyncController {
    machine: StoredValue<Rc<RefCell<DraftSyncMachine>>, LocalStorage>,
    flush_waiters: StoredValue<Rc<RefCell<Vec<Waker>>>, LocalStorage>,
    in_flight_control: StoredValue<Option<Rc<RefCell<InFlightControl>>>, LocalStorage>,
    last_put_error: StoredValue<Option<ClientApiError>>,
    timer: StoredValue<DraftDebounceTimer, LocalStorage>,
    fetch_retry_timer: StoredValue<DraftDebounceTimer, LocalStorage>,
    generation: StoredValue<u64>,
    active_target: StoredValue<Option<DraftSyncTarget>>,
    local_body: RwSignal<String>,
    synced_body: RwSignal<String>,
    local_title: RwSignal<String>,
    synced_title: RwSignal<String>,
    is_composing: RwSignal<bool>,
    deferred_remote_attachments: StoredValue<Option<RemoteDraftUpdate>, LocalStorage>,
    on_remote: StoredValue<Option<RemoteHookFn>, LocalStorage>,
    on_deferred_dictation: StoredValue<Option<DeferredDictationHookFn>, LocalStorage>,
    toast: Option<Callback<(String, bool)>>,
}

impl DraftSyncController {
    #[must_use]
    pub fn new(target: Memo<Option<DraftSyncTarget>>) -> Self {
        let toast = use_context::<DraftToastCtx>().map(|ctx| ctx.0);
        let controller = Self {
            machine: StoredValue::new_local(Rc::new(RefCell::new(DraftSyncMachine::new()))),
            flush_waiters: StoredValue::new_local(Rc::new(RefCell::new(Vec::new()))),
            in_flight_control: StoredValue::new_local(None),
            last_put_error: StoredValue::new(None),
            timer: StoredValue::new_local(DraftDebounceTimer::new()),
            fetch_retry_timer: StoredValue::new_local(DraftDebounceTimer::new()),
            generation: StoredValue::new(0_u64),
            active_target: StoredValue::new(None),
            local_body: RwSignal::new(String::new()),
            synced_body: RwSignal::new(String::new()),
            local_title: RwSignal::new(String::new()),
            synced_title: RwSignal::new(String::new()),
            is_composing: RwSignal::new(false),
            deferred_remote_attachments: StoredValue::new_local(None),
            on_remote: StoredValue::new_local(None),
            on_deferred_dictation: StoredValue::new_local(None),
            toast,
        };
        let flusher_id = register_dirty_flusher(Rc::new(move || {
            let active = controller.active_target.try_get_value().flatten()?;
            controller
                .machine
                .try_with_value(|cell| {
                    let machine = cell.borrow();
                    if machine.has_unsynced_changes() {
                        Some((
                            active,
                            machine.local().clone(),
                            Some(machine.expected_revision()),
                        ))
                    } else {
                        None
                    }
                })
                .flatten()
        }));
        let drafts_revs = use_context::<DraftsRevs>();
        let target_effect = Effect::new(move |prev_target: Option<Option<DraftSyncTarget>>| {
            let next_target = target.get();
            let previous = prev_target.flatten();
            if next_target != previous {
                controller.switch_target(previous, next_target.clone());
            }
            next_target
        });
        let ws_effect = Effect::new(move |prev_rev: Option<(Option<DraftScopeKindWire>, u64)>| {
            let scope = target.with(|t| t.as_ref().map(|entry| entry.scope_kind));
            let rev = scope
                .and_then(|kind| drafts_revs.and_then(|revs| revs.signal_for_scope(kind)))
                .map_or(0, |sig| sig.get());
            if let Some((prev_scope, prev_num)) = prev_rev
                && prev_scope == scope
                && prev_num != rev
            {
                controller.fetch_remote_current();
            }
            (scope, rev)
        });
        on_cleanup(move || {
            unregister_dirty_flusher(flusher_id);
            target_effect.stop();
            ws_effect.stop();
            controller.flush_unmount();
        });
        controller
    }

    pub fn set_on_remote(self, hook: impl Fn(Option<RemoteDraftUpdate>) + 'static) {
        if !self.on_remote.is_disposed() {
            self.on_remote
                .set_value(Some(Rc::new(hook) as RemoteHookFn));
        }
    }

    pub fn set_on_deferred_dictation(self, hook: impl Fn(String) + 'static) {
        if !self.on_deferred_dictation.is_disposed() {
            self.on_deferred_dictation
                .set_value(Some(Rc::new(hook) as DeferredDictationHookFn));
        }
    }

    #[must_use]
    pub fn local_body(self) -> Signal<String> {
        Signal::from(self.local_body)
    }

    #[must_use]
    pub fn synced_body(self) -> Signal<String> {
        Signal::from(self.synced_body)
    }

    #[must_use]
    pub fn local_title(self) -> Signal<String> {
        Signal::from(self.local_title)
    }

    #[must_use]
    pub fn synced_title(self) -> Signal<String> {
        Signal::from(self.synced_title)
    }

    #[must_use]
    pub fn is_composing(self) -> Signal<bool> {
        Signal::from(self.is_composing)
    }

    pub fn set_composing(self, composing: bool) {
        if !self.is_composing.is_disposed() {
            self.is_composing.set(composing);
        }
        let Some(cell) = self.machine.try_with_value(Rc::clone) else {
            return;
        };
        let outcome = cell.borrow_mut().set_composing(composing);
        match outcome {
            ComposingEndedOutcome::None => {}
            ComposingEndedOutcome::AppliedRemote => {
                self.sync_signals_from_machine(&cell.borrow());
                let deferred = self
                    .deferred_remote_attachments
                    .try_update_value(Option::take)
                    .flatten();
                if let Some(Some(hook)) = self.on_remote.try_with_value(Clone::clone) {
                    hook(deferred);
                }
            }
            ComposingEndedOutcome::AppliedDictation(dictation_outcome) => {
                self.sync_signals_from_machine(&cell.borrow());
                if dictation_outcome.has_unsent_local {
                    self.flush_now();
                } else {
                    self.cancel_timer();
                }
                if let Some(Some(hook)) = self.on_deferred_dictation.try_with_value(Clone::clone) {
                    hook(dictation_outcome.body);
                }
            }
        }
    }

    pub fn set_body(self, body: String) {
        self.update_local(|snap| snap.body = body);
    }

    pub fn set_title(self, title: String) {
        self.update_local(|snap| {
            snap.title = (!title.is_empty()).then_some(title);
        });
    }

    pub fn set_attachment_ids(self, attachment_ids: Vec<String>) {
        self.update_local(|snap| snap.attachment_ids = attachment_ids);
    }

    pub fn update_local(self, mutate: impl FnOnce(&mut DraftSnapshot)) {
        let Some(cell) = self.machine.try_with_value(Rc::clone) else {
            return;
        };
        let next = {
            let mut next = cell.borrow().local().clone();
            mutate(&mut next);
            next
        };
        self.apply_local_snapshot(next);
    }

    pub fn apply_local_snapshot(self, next: DraftSnapshot) {
        let Some(cell) = self.machine.try_with_value(Rc::clone) else {
            return;
        };
        let target = self.active_target.try_get_value().flatten();
        let now_ms = now_millis_monotonic();
        let action = cell.borrow_mut().record_local_edit(next, now_ms);
        self.sync_signals_from_machine(&cell.borrow());
        let Some(target) = target else {
            return;
        };
        let epoch = self.generation.try_get_value().unwrap_or(0);
        match action {
            DraftScheduleAction::CancelTimers => self.cancel_timer(),
            DraftScheduleAction::WaitForInFlight => {}
            DraftScheduleAction::ScheduleTimerMs(delay_ms) => {
                self.arm_timer(delay_ms, target, epoch);
            }
            DraftScheduleAction::FlushNow(payload) => {
                self.cancel_timer();
                self.spawn_put(target, epoch, payload);
            }
        }
    }

    #[must_use]
    pub fn synced_revision(self) -> Option<i64> {
        self.machine
            .try_with_value(|cell| cell.borrow().synced_revision())
            .flatten()
    }

    pub fn cancel_pending_timer(self) {
        self.cancel_timer();
    }

    pub fn apply_server_dictation_body(
        self,
        body: String,
        revision: i64,
    ) -> Option<DictationBodyOutcome> {
        let cell = self.machine.try_with_value(Rc::clone)?;
        let outcome = cell
            .borrow_mut()
            .apply_server_dictation_body(body, revision)?;
        if !outcome.has_unsent_local {
            self.cancel_timer();
        }
        self.sync_signals_from_machine(&cell.borrow());
        if outcome.has_unsent_local {
            self.flush_now();
        }
        Some(outcome)
    }

    pub async fn flush_and_wait(self) -> Result<Option<i64>, ClientApiError> {
        self.cancel_timer();
        let target = self
            .active_target
            .try_get_value()
            .flatten()
            .ok_or(ClientApiError::RequestBuild)?;
        let epoch = self.generation.try_get_value().unwrap_or(0);
        self.wait_until_idle(epoch).await;
        if self.generation.try_get_value() != Some(epoch) {
            return Err(ClientApiError::RequestBuild);
        }
        let payload = self
            .machine
            .try_with_value(|cell| cell.borrow_mut().flush_now())
            .flatten();
        if let Some(first_payload) = payload {
            let control = Rc::new(RefCell::new(InFlightControl::default()));
            if !self.in_flight_control.is_disposed() {
                self.in_flight_control.set_value(Some(Rc::clone(&control)));
            }
            self.run_put_loop(target, epoch, first_payload, control)
                .await;
        }
        if self.generation.try_get_value() != Some(epoch) {
            return Err(ClientApiError::RequestBuild);
        }
        let still_dirty = self
            .machine
            .try_with_value(|cell| cell.borrow().has_unsynced_changes())
            .unwrap_or(false);
        if still_dirty {
            let err = self
                .last_put_error
                .try_get_value()
                .flatten()
                .unwrap_or(ClientApiError::Network);
            return Err(err);
        }
        Ok(self.synced_revision())
    }

    pub fn flush_now(self) {
        self.cancel_timer();
        let Some(target) = self.active_target.try_get_value().flatten() else {
            return;
        };
        let Some(cell) = self.machine.try_with_value(Rc::clone) else {
            return;
        };
        let payload = cell.borrow_mut().flush_now();
        if let Some(snapshot) = payload {
            let epoch = self.generation.try_get_value().unwrap_or(0);
            self.spawn_put(target, epoch, snapshot);
        }
    }

    pub fn clear_now(self, send_delete: bool) {
        let target = self.active_target.try_get_value().flatten();
        let current_rev = self.synced_revision();
        self.clear_locally(DraftSyncMachine::mark_cleared);
        if send_delete && let Some(target) = target {
            delete_server_draft_bg(target, current_rev);
        }
    }

    pub fn begin_send_clear(self) -> Option<SendClearToken> {
        let mut token = None;
        self.clear_locally(|machine| token = Some(machine.begin_send_clear()));
        token
    }

    pub fn finish_send_clear(self, token: SendClearToken) {
        self.settle_send_clear(token, None);
    }

    fn settle_send_clear(self, token: SendClearToken, cleared_revision: Option<i64>) {
        let refetch = self
            .machine
            .try_with_value(|cell| cell.borrow_mut().finish_send_clear(token, cleared_revision))
            .unwrap_or(false);
        if refetch {
            self.fetch_remote_current();
        }
    }

    fn clear_locally(self, clear: impl FnOnce(&mut DraftSyncMachine)) {
        self.cancel_timer();
        let detached_put = self
            .in_flight_control
            .try_update_value(Option::take)
            .flatten();
        if !self.generation.is_disposed() {
            self.generation.update_value(|epoch| {
                *epoch = epoch.wrapping_add(1);
            });
        }
        if let Some(cell) = self.machine.try_with_value(Rc::clone) {
            clear(&mut cell.borrow_mut());
            if let Some(control) = detached_put {
                control.borrow_mut().cleared_by_send =
                    Some(cell.borrow_mut().track_pending_clear());
            }
            self.sync_signals_from_machine(&cell.borrow());
        }
        self.wake_flush_waiters();
    }

    fn switch_target(self, previous: Option<DraftSyncTarget>, next: Option<DraftSyncTarget>) {
        self.cancel_timer();
        self.cancel_fetch_retry_timer();
        if let Some(prev_target) = previous {
            self.handoff_dirty_for_target(prev_target);
        }

        let next_epoch = self
            .generation
            .try_update_value(|epoch| {
                *epoch = epoch.wrapping_add(1);
                *epoch
            })
            .unwrap_or(0);
        if !self.active_target.is_disposed() {
            self.active_target.set_value(next.clone());
        }
        if !self.deferred_remote_attachments.is_disposed() {
            self.deferred_remote_attachments.set_value(None);
        }
        if !self.last_put_error.is_disposed() {
            self.last_put_error.set_value(None);
        }
        if let Some(cell) = self.machine.try_with_value(Rc::clone) {
            cell.borrow_mut().reset();
            self.sync_signals_from_machine(&cell.borrow());
        }
        self.wake_flush_waiters();
        if let Some(target) = next {
            self.spawn_fetch(target, next_epoch, true);
        }
    }

    fn handoff_dirty_for_target(self, target: DraftSyncTarget) {
        let action = self
            .machine
            .try_with_value(|cell| cell.borrow().plan_handoff())
            .unwrap_or(HandoffAction::None);
        let control = self
            .in_flight_control
            .try_update_value(Option::take)
            .flatten();
        match action {
            HandoffAction::None => {}
            HandoffAction::ChainAfterInFlight(latest) => {
                if let Some(ctrl) = control {
                    ctrl.borrow_mut().handoff = Some(latest);
                } else {
                    persist_server_draft_bg(target, latest);
                }
            }
            HandoffAction::SendNow {
                payload,
                expected_revision,
            } => {
                persist_server_draft_bg_with_rev(target, payload, expected_revision);
            }
        }
    }

    fn fetch_remote_current(self) {
        let Some(target) = self.active_target.try_get_value().flatten() else {
            return;
        };
        let epoch = self.generation.try_get_value().unwrap_or(0);
        self.spawn_fetch(target, epoch, false);
    }

    fn spawn_fetch(self, target: DraftSyncTarget, epoch: u64, is_initial: bool) {
        spawn_local(async move {
            let outcome = api::fetch_server_draft(
                target.project_id.as_deref(),
                target.scope_kind,
                &target.target_id,
            )
            .await;
            if self.generation.try_get_value() != Some(epoch) {
                return;
            }
            let fetched = match outcome {
                Ok(resp) => resp,
                Err(err) => {
                    if is_initial && !err.is_permanent_client_error() {
                        self.arm_fetch_retry_timer(target, epoch);
                    }
                    return;
                }
            };
            let Some(cell) = self.machine.try_with_value(Rc::clone) else {
                return;
            };
            if fetched.draft.is_some() {
                remove_legacy_local_draft(&target);
            } else if is_initial && let Some(legacy) = read_legacy_local_draft(&target) {
                let is_clean = {
                    let machine = cell.borrow();
                    !machine.is_in_flight() && !machine.has_unsynced_changes()
                };
                if is_clean {
                    cell.borrow_mut().mark_initialized_empty(fetched.revision);
                    self.migrate_legacy_draft_into_controller(&target, epoch, legacy);
                    return;
                }
            }

            let remote_snapshot = fetched.draft.as_ref().map(DraftSnapshot::from_dto);
            let update_payload =
                fetched
                    .draft
                    .as_ref()
                    .zip(remote_snapshot.as_ref())
                    .map(|(dto, snapshot)| RemoteDraftUpdate {
                        snapshot: snapshot.clone(),
                        attachments: dto.attachments.clone(),
                        updated_at: dto.updated_at,
                    });
            let applied = cell
                .borrow_mut()
                .apply_remote_snapshot(remote_snapshot.as_ref(), fetched.revision);
            if applied {
                self.sync_signals_from_machine(&cell.borrow());
                if let Some(Some(hook)) = self.on_remote.try_with_value(Clone::clone) {
                    hook(update_payload);
                }
            } else if !self.is_composing.is_disposed()
                && self.is_composing.get_untracked()
                && !self.deferred_remote_attachments.is_disposed()
            {
                self.deferred_remote_attachments.set_value(update_payload);
            }
        });
    }

    fn migrate_legacy_draft_into_controller(
        self,
        target: &DraftSyncTarget,
        epoch: u64,
        legacy: DraftSnapshot,
    ) {
        if let Some(Some(hook)) = self.on_remote.try_with_value(Clone::clone) {
            hook(Some(RemoteDraftUpdate {
                snapshot: legacy.clone(),
                attachments: Vec::new(),
                updated_at: 0,
            }));
        }
        self.apply_local_snapshot(legacy);
        let target_for_cleanup = target.clone();
        spawn_local(async move {
            if self.generation.try_get_value() == Some(epoch) && self.flush_and_wait().await.is_ok()
            {
                remove_legacy_local_draft(&target_for_cleanup);
            }
        });
    }

    fn arm_fetch_retry_timer(self, target: DraftSyncTarget, epoch: u64) {
        if self.fetch_retry_timer.is_disposed() {
            return;
        }
        self.fetch_retry_timer.update_value(|timer| {
            timer.arm(DRAFT_RETRY_DELAY_MS, move || {
                if self.generation.try_get_value() != Some(epoch) {
                    return;
                }
                self.spawn_fetch(target, epoch, true);
            });
        });
    }

    fn cancel_fetch_retry_timer(self) {
        if !self.fetch_retry_timer.is_disposed() {
            self.fetch_retry_timer
                .update_value(DraftDebounceTimer::cancel);
        }
    }

    fn arm_timer(self, delay_ms: u64, target: DraftSyncTarget, epoch: u64) {
        if self.timer.is_disposed() {
            return;
        }
        self.timer.update_value(|timer| {
            timer.arm(delay_ms, move || {
                if self.generation.try_get_value() != Some(epoch) {
                    return;
                }
                let Some(cell) = self.machine.try_with_value(Rc::clone) else {
                    return;
                };
                if let Some(payload) = cell.borrow_mut().on_timer_fired() {
                    self.spawn_put(target, epoch, payload);
                }
            });
        });
    }

    fn cancel_timer(self) {
        if !self.timer.is_disposed() {
            self.timer.update_value(DraftDebounceTimer::cancel);
        }
    }

    fn flush_unmount(self) {
        self.cancel_timer();
        self.cancel_fetch_retry_timer();
        if let Some(target) = self.active_target.try_get_value().flatten() {
            self.handoff_dirty_for_target(target);
        }
    }

    fn spawn_put(self, target: DraftSyncTarget, epoch: u64, first_payload: DraftSnapshot) {
        let control = Rc::new(RefCell::new(InFlightControl::default()));
        if !self.in_flight_control.is_disposed() {
            self.in_flight_control.set_value(Some(Rc::clone(&control)));
        }
        spawn_local(async move {
            self.run_put_loop(target, epoch, first_payload, control)
                .await;
        });
    }

    async fn run_put_loop(
        self,
        target: DraftSyncTarget,
        epoch: u64,
        first_payload: DraftSnapshot,
        control: Rc<RefCell<InFlightControl>>,
    ) {
        let mut current = first_payload;
        let mut conflict_retries = 0_u8;
        loop {
            let expected_revision = self
                .machine
                .try_with_value(|cell| cell.borrow().expected_revision());
            let request = PutServerDraftRequest {
                scope_kind: target.scope_kind,
                target_id: target.target_id.clone(),
                body: current.body.clone(),
                title: current.title.clone(),
                attachment_ids: current.attachment_ids.clone(),
                quotes: current.quotes.clone(),
                expected_revision,
            };
            match api::put_server_draft(target.project_id.as_deref(), &request).await {
                Ok(PutServerDraftOutcome::Saved(saved)) => {
                    let server_rev = saved
                        .revision
                        .or_else(|| saved.draft.as_ref().map(|d| d.revision));
                    if self.generation.try_get_value() != Some(epoch) {
                        self.finish_detached_in_flight(target, &control, server_rev)
                            .await;
                        break;
                    }
                    match self.handle_put_saved(&current, server_rev) {
                        Some(follow_up) => {
                            conflict_retries = 0;
                            current = follow_up;
                        }
                        None => break,
                    }
                }
                Ok(PutServerDraftOutcome::Conflict(conflict)) => {
                    if self.generation.try_get_value() != Some(epoch) {
                        self.finish_detached_in_flight(target, &control, conflict.revision)
                            .await;
                        break;
                    }
                    match self.handle_put_conflict(&conflict, conflict_retries) {
                        Some(retry_payload) => {
                            conflict_retries = conflict_retries.saturating_add(1);
                            current = retry_payload;
                        }
                        None => break,
                    }
                }
                Err(err) => {
                    if self.generation.try_get_value() != Some(epoch) {
                        self.finish_detached_in_flight(target, &control, None).await;
                        break;
                    }
                    self.handle_put_error(&target, epoch, err);
                    break;
                }
            }
        }
        if self.generation.try_get_value() == Some(epoch) && !self.in_flight_control.is_disposed() {
            self.in_flight_control.set_value(None);
        }
        self.wake_flush_waiters();
    }

    async fn finish_detached_in_flight(
        self,
        target: DraftSyncTarget,
        control: &Rc<RefCell<InFlightControl>>,
        saved_revision: Option<i64>,
    ) {
        let (handoff, cleared_by_send) = {
            let mut ctrl = control.borrow_mut();
            (ctrl.handoff.take(), ctrl.cleared_by_send.take())
        };
        if let Some(latest) = handoff {
            persist_chained_handoff(&target, latest, saved_revision).await;
        }
        if let Some(token) = cleared_by_send {
            if let Some(rev) = saved_revision
                && let Err(err) = api::delete_server_draft(
                    target.project_id.as_deref(),
                    target.scope_kind,
                    &target.target_id,
                    Some(rev),
                )
                .await
            {
                leptos::logging::warn!("post-clear stale draft cleanup failed: {err}");
            }
            self.settle_send_clear(token, saved_revision);
        }
    }

    fn handle_put_saved(
        self,
        sent: &DraftSnapshot,
        server_rev: Option<i64>,
    ) -> Option<DraftSnapshot> {
        if !self.last_put_error.is_disposed() {
            self.last_put_error.set_value(None);
        }
        let cell = self.machine.try_with_value(Rc::clone)?;
        let next = cell.borrow_mut().on_save_ack(sent, server_rev);
        self.sync_signals_from_machine(&cell.borrow());
        next
    }

    fn handle_put_conflict(
        self,
        conflict: &ServerDraftConflictResponse,
        conflict_retries: u8,
    ) -> Option<DraftSnapshot> {
        let cell = self.machine.try_with_value(Rc::clone)?;
        let remote_snapshot = conflict.draft.as_ref().map(DraftSnapshot::from_dto);
        let remote_update =
            conflict
                .draft
                .as_ref()
                .zip(remote_snapshot.as_ref())
                .map(|(dto, snap)| RemoteDraftUpdate {
                    snapshot: snap.clone(),
                    attachments: dto.attachments.clone(),
                    updated_at: dto.updated_at,
                });
        let allow_retry = conflict_retries < MAX_CONFLICT_RETRIES;
        let resolution = cell.borrow_mut().on_save_conflict(
            remote_snapshot.as_ref(),
            conflict.revision,
            allow_retry,
        );
        self.sync_signals_from_machine(&cell.borrow());
        match resolution {
            ConflictResolution::RetryLocal(retry_payload) => Some(retry_payload),
            ConflictResolution::AdoptRemote => {
                if let Some(Some(hook)) = self.on_remote.try_with_value(Clone::clone) {
                    hook(remote_update);
                }
                None
            }
            ConflictResolution::Synced => None,
        }
    }

    fn handle_put_error(self, target: &DraftSyncTarget, epoch: u64, err: ClientApiError) {
        let permanent = err.is_permanent_client_error();
        let message = permanent.then(|| format!("Draft could not be saved: {err}"));
        if !self.last_put_error.is_disposed() {
            self.last_put_error.set_value(Some(err));
        }
        let Some(cell) = self.machine.try_with_value(Rc::clone) else {
            return;
        };
        let retry_delay = cell
            .borrow_mut()
            .on_save_error(now_millis_monotonic(), permanent);
        if let Some(message) = message {
            if let Some(toast) = self.toast {
                toast.run((message, true));
            }
        } else if let Some(delay_ms) = retry_delay {
            self.arm_timer(delay_ms, target.clone(), epoch);
        }
    }

    async fn wait_until_idle(self, epoch: u64) {
        std::future::poll_fn(|cx| {
            if self.generation.try_get_value() != Some(epoch) {
                return Poll::Ready(());
            }
            let in_flight = self
                .machine
                .try_with_value(|cell| cell.borrow().is_in_flight())
                .unwrap_or(false);
            if !in_flight {
                return Poll::Ready(());
            }
            if let Some(waiters) = self.flush_waiters.try_with_value(Rc::clone) {
                waiters.borrow_mut().push(cx.waker().clone());
                Poll::Pending
            } else {
                Poll::Ready(())
            }
        })
        .await;
    }

    fn wake_flush_waiters(self) {
        let drained = self
            .flush_waiters
            .try_with_value(|waiters| std::mem::take(&mut *waiters.borrow_mut()));
        if let Some(waiters) = drained {
            for waker in waiters {
                waker.wake();
            }
        }
    }

    fn sync_signals_from_machine(self, machine: &DraftSyncMachine) {
        if !self.local_body.is_disposed() && self.local_body.get_untracked() != machine.local().body
        {
            self.local_body.set(machine.local().body.clone());
        }
        if !self.synced_body.is_disposed()
            && self.synced_body.get_untracked() != machine.synced().body
        {
            self.synced_body.set(machine.synced().body.clone());
        }
        let next_local_title = machine.local().title.as_deref().unwrap_or("");
        if !self.local_title.is_disposed() && self.local_title.get_untracked() != next_local_title {
            self.local_title.set(next_local_title.to_owned());
        }
        let next_synced_title = machine.synced().title.as_deref().unwrap_or("");
        if !self.synced_title.is_disposed()
            && self.synced_title.get_untracked() != next_synced_title
        {
            self.synced_title.set(next_synced_title.to_owned());
        }
    }
}

async fn persist_chained_handoff(
    target: &DraftSyncTarget,
    latest: DraftSnapshot,
    saved_revision: Option<i64>,
) {
    let normalized = latest.normalized();
    let req = PutServerDraftRequest {
        scope_kind: target.scope_kind,
        target_id: target.target_id.clone(),
        body: normalized.body,
        title: normalized.title,
        attachment_ids: normalized.attachment_ids,
        quotes: normalized.quotes,
        expected_revision: saved_revision,
    };
    match api::put_server_draft(target.project_id.as_deref(), &req).await {
        Ok(PutServerDraftOutcome::Saved(_)) => {}
        Ok(PutServerDraftOutcome::Conflict(conflict)) => {
            let retry = PutServerDraftRequest {
                expected_revision: conflict.revision,
                ..req
            };
            if let Err(err) = api::put_server_draft(target.project_id.as_deref(), &retry).await {
                leptos::logging::warn!("handoff draft retry failed: {err}");
            }
        }
        Err(err) => leptos::logging::warn!("handoff draft save failed: {err}"),
    }
}

pub fn persist_server_draft_bg(target: DraftSyncTarget, snapshot: DraftSnapshot) {
    persist_server_draft_bg_with_rev(target, snapshot, None);
}

fn persist_server_draft_bg_with_rev(
    target: DraftSyncTarget,
    snapshot: DraftSnapshot,
    expected_revision: Option<i64>,
) {
    if !target.is_valid() {
        return;
    }
    let normalized = snapshot.normalized();
    spawn_local(async move {
        let request = PutServerDraftRequest {
            scope_kind: target.scope_kind,
            target_id: target.target_id,
            body: normalized.body,
            title: normalized.title,
            attachment_ids: normalized.attachment_ids,
            quotes: normalized.quotes,
            expected_revision,
        };
        match api::put_server_draft(target.project_id.as_deref(), &request).await {
            Ok(PutServerDraftOutcome::Saved(_)) => {}
            Ok(PutServerDraftOutcome::Conflict(conflict)) => {
                let retry = PutServerDraftRequest {
                    expected_revision: conflict.revision,
                    ..request
                };
                if let Err(err) = api::put_server_draft(target.project_id.as_deref(), &retry).await
                {
                    leptos::logging::warn!("background draft save retry failed: {err}");
                }
            }
            Err(err) => leptos::logging::warn!("background draft save failed: {err}"),
        }
    });
}

pub fn merge_and_persist_server_draft_bg(
    target: DraftSyncTarget,
    incoming: DraftSnapshot,
    prepend_body: bool,
) {
    if !target.is_valid() || incoming.is_empty() {
        return;
    }
    let incoming = incoming.normalized();
    spawn_local(async move {
        let (existing_snap, mut expected_rev) = match api::fetch_server_draft(
            target.project_id.as_deref(),
            target.scope_kind,
            &target.target_id,
        )
        .await
        {
            Ok(resp) => (
                resp.draft
                    .as_ref()
                    .map(DraftSnapshot::from_dto)
                    .unwrap_or_default(),
                Some(resp.revision.unwrap_or(0)),
            ),
            Err(_) => (DraftSnapshot::default(), None),
        };
        let mut merged = merge_draft_snapshots(&existing_snap, &incoming, prepend_body);
        for attempt in 0..=MAX_CONFLICT_RETRIES {
            let request = PutServerDraftRequest {
                scope_kind: target.scope_kind,
                target_id: target.target_id.clone(),
                body: merged.body.clone(),
                title: merged.title.clone(),
                attachment_ids: merged.attachment_ids.clone(),
                quotes: merged.quotes.clone(),
                expected_revision: expected_rev,
            };
            match api::put_server_draft(target.project_id.as_deref(), &request).await {
                Ok(PutServerDraftOutcome::Conflict(conflict)) if attempt < MAX_CONFLICT_RETRIES => {
                    let current = conflict
                        .draft
                        .as_ref()
                        .map(DraftSnapshot::from_dto)
                        .unwrap_or_default();
                    merged = merge_draft_snapshots(&current, &incoming, prepend_body);
                    expected_rev = Some(conflict.revision.unwrap_or(0));
                }
                Ok(PutServerDraftOutcome::Saved(_) | PutServerDraftOutcome::Conflict(_)) => break,
                Err(err) => {
                    leptos::logging::warn!("background draft merge save failed: {err}");
                    break;
                }
            }
        }
    });
}

pub fn merge_source_into_target_server_draft_bg(
    source: DraftSyncTarget,
    target: DraftSyncTarget,
    extra: DraftSnapshot,
    clear_source: bool,
    prepend_body: bool,
) {
    if !target.is_valid() {
        return;
    }
    spawn_local(async move {
        let (source_snap, source_rev) = if source.is_valid() {
            match api::fetch_server_draft(
                source.project_id.as_deref(),
                source.scope_kind,
                &source.target_id,
            )
            .await
            {
                Ok(resp) => (
                    resp.draft
                        .as_ref()
                        .map(DraftSnapshot::from_dto)
                        .unwrap_or_default(),
                    resp.revision,
                ),
                Err(_) => (DraftSnapshot::default(), None),
            }
        } else {
            (DraftSnapshot::default(), None)
        };
        let combined_incoming = merge_draft_snapshots(&source_snap, &extra, prepend_body);
        if !combined_incoming.is_empty() {
            let (existing_target, mut expected_rev) = match api::fetch_server_draft(
                target.project_id.as_deref(),
                target.scope_kind,
                &target.target_id,
            )
            .await
            {
                Ok(resp) => (
                    resp.draft
                        .as_ref()
                        .map(DraftSnapshot::from_dto)
                        .unwrap_or_default(),
                    Some(resp.revision.unwrap_or(0)),
                ),
                Err(_) => (DraftSnapshot::default(), None),
            };
            let mut merged =
                merge_draft_snapshots(&existing_target, &combined_incoming, prepend_body);
            for attempt in 0..=MAX_CONFLICT_RETRIES {
                let request = PutServerDraftRequest {
                    scope_kind: target.scope_kind,
                    target_id: target.target_id.clone(),
                    body: merged.body.clone(),
                    title: merged.title.clone(),
                    attachment_ids: merged.attachment_ids.clone(),
                    quotes: merged.quotes.clone(),
                    expected_revision: expected_rev,
                };
                match api::put_server_draft(target.project_id.as_deref(), &request).await {
                    Ok(PutServerDraftOutcome::Conflict(conflict))
                        if attempt < MAX_CONFLICT_RETRIES =>
                    {
                        let current = conflict
                            .draft
                            .as_ref()
                            .map(DraftSnapshot::from_dto)
                            .unwrap_or_default();
                        merged = merge_draft_snapshots(&current, &combined_incoming, prepend_body);
                        expected_rev = Some(conflict.revision.unwrap_or(0));
                    }
                    Ok(PutServerDraftOutcome::Saved(_) | PutServerDraftOutcome::Conflict(_)) => {
                        break;
                    }
                    Err(err) => {
                        leptos::logging::warn!("background moved draft save failed: {err}");
                        break;
                    }
                }
            }
        }
        if clear_source
            && source.is_valid()
            && let Err(err) = api::delete_server_draft(
                source.project_id.as_deref(),
                source.scope_kind,
                &source.target_id,
                source_rev,
            )
            .await
        {
            leptos::logging::warn!("background source draft clear failed: {err}");
        }
    });
}

pub fn delete_server_draft_bg(target: DraftSyncTarget, expected_revision: Option<i64>) {
    if !target.is_valid() {
        return;
    }
    spawn_local(async move {
        if let Err(err) = api::delete_server_draft(
            target.project_id.as_deref(),
            target.scope_kind,
            &target.target_id,
            expected_revision,
        )
        .await
        {
            leptos::logging::warn!("background draft delete failed: {err}");
        }
    });
}

pub fn sync_mirror_geometry(textarea: &HtmlTextAreaElement, mirror: &HtmlElement) {
    let textarea_html: &HtmlElement = textarea.as_ref();
    let style = mirror.style();
    let client_w = textarea.client_width();
    let client_h = textarea.client_height();
    if client_w > 0
        && let Err(err) = style.set_property("width", &format!("{client_w}px"))
    {
        web_sys::console::warn_2(&"draft mirror width failed".into(), &err);
    }
    if client_h > 0
        && let Err(err) = style.set_property("height", &format!("{client_h}px"))
    {
        web_sys::console::warn_2(&"draft mirror height failed".into(), &err);
    }
    if let Err(err) = style.set_property("left", &format!("{}px", textarea_html.offset_left())) {
        web_sys::console::warn_2(&"draft mirror left failed".into(), &err);
    }
    if let Err(err) = style.set_property("top", &format!("{}px", textarea_html.offset_top())) {
        web_sys::console::warn_2(&"draft mirror top failed".into(), &err);
    }
    mirror.set_scroll_top(textarea.scroll_top());
    mirror.set_scroll_left(textarea.scroll_left());
}

#[must_use]
pub fn draft_sync_textarea_class(base_class: &str, mirror_active: bool) -> String {
    if mirror_active {
        format!("{base_class} bs-draft-sync-active")
    } else {
        base_class.to_owned()
    }
}

struct TextareaResizeWatcher {
    observer: ResizeObserver,
    _callback: Closure<dyn FnMut()>,
}

impl Drop for TextareaResizeWatcher {
    fn drop(&mut self) {
        self.observer.disconnect();
    }
}

#[component]
pub fn DraftSyncMirror(
    textarea_ref: NodeRef<Textarea>,
    synced_text: Signal<String>,
    local_text: Signal<String>,
    is_composing: Signal<bool>,
    mirror_class: String,
    #[prop(default = None)] sync_tick: Option<ReadSignal<u64>>,
) -> impl IntoView {
    let mirror_ref = NodeRef::<Div>::new();
    let runs = Memo::new(move |_| {
        let synced = synced_text.get();
        let local = local_text.get();
        compute_draft_sync_runs(&synced, &local)
    });
    let active = Memo::new(move |_| {
        should_render_body_mirror(is_composing.get(), &synced_text.get(), &local_text.get())
    });

    let resize_watcher = StoredValue::new_local(Option::<TextareaResizeWatcher>::None);
    let attach_resize_observer = Effect::new(move |_| {
        let Some(ta) = textarea_ref.get() else {
            resize_watcher.set_value(None);
            return;
        };
        let cb = Closure::<dyn FnMut()>::new(move || {
            if let (Some(textarea), Some(mirror)) = (
                textarea_ref.try_get_untracked().flatten(),
                mirror_ref.try_get_untracked().flatten(),
            ) {
                sync_mirror_geometry(&textarea, mirror.as_ref());
            }
        });
        match ResizeObserver::new(cb.as_ref().unchecked_ref()) {
            Ok(observer) => {
                observer.observe(ta.as_ref());
                resize_watcher.set_value(Some(TextareaResizeWatcher {
                    observer,
                    _callback: cb,
                }));
            }
            Err(err) => {
                web_sys::console::warn_2(&"draft mirror ResizeObserver failed".into(), &err);
                resize_watcher.set_value(None);
            }
        }
    });

    let sync_effect = Effect::new(move |_| {
        let is_active = active.get();
        local_text.track();
        if let Some(tick) = sync_tick {
            tick.track();
        }
        if !is_active {
            return;
        }
        if let (Some(ta), Some(m)) = (
            textarea_ref.try_get().flatten(),
            mirror_ref.try_get().flatten(),
        ) {
            sync_mirror_geometry(&ta, m.as_ref());
        }
    });
    on_cleanup(move || {
        attach_resize_observer.stop();
        sync_effect.stop();
        if !resize_watcher.is_disposed() {
            resize_watcher.set_value(None);
        }
    });

    let mirror_class_stored = StoredValue::new(mirror_class);
    view! {
        <Show when=move || active.get()>
            <div
                node_ref=mirror_ref
                aria-hidden="true"
                class=move || mirror_class_stored.with_value(|cls| format!("bs-draft-sync-mirror {cls}"))
            >
                {move || {
                    let current_runs = runs.get();
                    let trailing_newline = local_text.with(|text| text.ends_with('\n'));
                    view! {
                        <>
                            {current_runs
                                .into_iter()
                                .map(|run| {
                                    let run_cls = match run.tone {
                                        DraftSyncTone::Synced => "bs-draft-sync-run-synced",
                                        DraftSyncTone::Unsynced => "bs-draft-sync-run-unsynced",
                                    };
                                    view! { <span class=run_cls>{run.text}</span> }
                                })
                                .collect_view()}
                            {trailing_newline.then_some("\u{200B}")}
                        </>
                    }
                }}
            </div>
        </Show>
    }
}

#[component]
pub fn SyncedTextarea(
    local_text: Signal<String>,
    synced_text: Signal<String>,
    textarea_class: String,
    mirror_class: String,
    placeholder: &'static str,
    #[prop(optional)] textarea_ref: Option<NodeRef<Textarea>>,
    #[prop(optional)] input_id: Option<String>,
    #[prop(optional)] aria_label: Option<&'static str>,
    #[prop(optional)] rows: Option<&'static str>,
    #[prop(default = Signal::stored(false))] disabled: Signal<bool>,
    #[prop(default = Signal::stored(false))] read_only: Signal<bool>,
    #[prop(default = Signal::stored(false))] invalid: Signal<bool>,
    #[prop(optional)] on_input: Option<Callback<String>>,
    #[prop(optional)] on_focus: Option<Callback<()>>,
    #[prop(optional)] on_blur: Option<Callback<()>>,
    #[prop(optional)] on_keydown: Option<Callback<KeyboardEvent>>,
    #[prop(optional)] on_paste: Option<Callback<web_sys::ClipboardEvent>>,
    #[prop(optional)] on_composing_change: Option<Callback<bool>>,
) -> impl IntoView {
    let textarea_ref = textarea_ref.unwrap_or_default();
    let is_composing = RwSignal::new(false);
    let (scroll_tick, set_scroll_tick) = signal(0_u64);
    let mirror_active = Memo::new(move |_| {
        should_render_body_mirror(is_composing.get(), &synced_text.get(), &local_text.get())
    });
    let textarea_class_stored = StoredValue::new(textarea_class);

    view! {
        <div class="bs-draft-sync-wrap">
            <textarea
                node_ref=textarea_ref
                id=input_id
                rows=rows
                aria-label=aria_label
                aria-invalid=move || if invalid.get() { "true" } else { "false" }
                placeholder=placeholder
                disabled=move || disabled.get()
                readonly=move || read_only.get()
                class=move || {
                    textarea_class_stored
                        .with_value(|base| draft_sync_textarea_class(base, mirror_active.get()))
                }
                prop:value=move || local_text.get()
                on:focus=move |_| {
                    if let Some(cb) = on_focus {
                        cb.run(());
                    }
                }
                on:blur=move |_| {
                    if let Some(cb) = on_blur {
                        cb.run(());
                    }
                }
                on:compositionstart=move |_| {
                    is_composing.set(true);
                    if let Some(cb) = on_composing_change {
                        cb.run(true);
                    }
                }
                on:compositionend=move |_| {
                    is_composing.set(false);
                    if let Some(cb) = on_composing_change {
                        cb.run(false);
                    }
                    set_scroll_tick.update(|t| *t = t.wrapping_add(1));
                }
                on:input=move |event| {
                    if let Some(cb) = on_input {
                        cb.run(event_target_value(&event));
                    }
                    set_scroll_tick.update(|t| *t = t.wrapping_add(1));
                }
                on:scroll=move |_| {
                    set_scroll_tick.update(|t| *t = t.wrapping_add(1));
                }
                on:paste=move |event| {
                    if let Some(cb) = on_paste {
                        cb.run(event);
                    }
                }
                on:keydown=move |event| {
                    if let Some(cb) = on_keydown {
                        cb.run(event);
                    }
                }
            ></textarea>
            <DraftSyncMirror
                textarea_ref=textarea_ref
                synced_text=synced_text
                local_text=local_text
                is_composing=Signal::from(is_composing)
                mirror_class=mirror_class
                sync_tick=Some(scroll_tick)
            />
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ComposingEndedOutcome, ConflictResolution, DRAFT_DEBOUNCE_MS, DRAFT_MAX_WAIT_MS,
        DictationBodyOutcome, DraftScheduleAction, DraftSnapshot, DraftSyncMachine, DraftSyncRun,
        DraftSyncTone, HandoffAction, compute_draft_sync_runs, decode_legacy_local_draft,
        has_unsynced_text, merge_draft_snapshots, quotes_to_dtos,
        reconcile_dictation_with_unsent_local, should_render_body_mirror,
    };

    fn run(tone: DraftSyncTone, text: &str) -> DraftSyncRun {
        DraftSyncRun {
            tone,
            text: text.to_owned(),
        }
    }

    fn snap(body: &str) -> DraftSnapshot {
        DraftSnapshot {
            body: body.to_owned(),
            ..DraftSnapshot::default()
        }
    }

    #[test]
    fn compute_runs_handles_identical_append_insert_prefix_delete_and_unicode() {
        assert_eq!(compute_draft_sync_runs("", ""), Vec::new());
        assert_eq!(
            compute_draft_sync_runs("hello", "hello"),
            vec![run(DraftSyncTone::Synced, "hello")]
        );
        assert!(!has_unsynced_text("hello", "hello"));

        assert_eq!(
            compute_draft_sync_runs("hello", "hello world"),
            vec![
                run(DraftSyncTone::Synced, "hello"),
                run(DraftSyncTone::Unsynced, " world"),
            ]
        );
        assert!(has_unsynced_text("hello", "hello world"));

        assert_eq!(
            compute_draft_sync_runs("hello world", "hello big world"),
            vec![
                run(DraftSyncTone::Synced, "hello "),
                run(DraftSyncTone::Unsynced, "big "),
                run(DraftSyncTone::Synced, "world"),
            ]
        );

        assert_eq!(
            compute_draft_sync_runs("hello world", "hey world"),
            vec![
                run(DraftSyncTone::Synced, "he"),
                run(DraftSyncTone::Unsynced, "y"),
                run(DraftSyncTone::Synced, " world"),
            ]
        );

        assert_eq!(
            compute_draft_sync_runs("hello world", "hello"),
            vec![run(DraftSyncTone::Synced, "hello")]
        );
        assert!(!has_unsynced_text("hello world", "hello"));

        assert_eq!(
            compute_draft_sync_runs("café 🚀", "café 🎉🚀"),
            vec![
                run(DraftSyncTone::Synced, "café "),
                run(DraftSyncTone::Unsynced, "🎉"),
                run(DraftSyncTone::Synced, "🚀"),
            ]
        );
    }

    #[test]
    fn sync_machine_debounces_caps_max_wait_coalesces_in_flight_and_acks() {
        let mut machine = DraftSyncMachine::new();

        assert_eq!(
            machine.record_local_edit(snap("h"), 100),
            DraftScheduleAction::ScheduleTimerMs(DRAFT_DEBOUNCE_MS)
        );
        assert!(should_render_body_mirror(
            false,
            &machine.synced().body,
            &machine.local().body
        ));

        assert_eq!(
            machine.record_local_edit(snap("he"), 900),
            DraftScheduleAction::ScheduleTimerMs(200)
        );

        assert_eq!(
            machine.record_local_edit(snap("hel"), 100 + DRAFT_MAX_WAIT_MS),
            DraftScheduleAction::FlushNow(snap("hel"))
        );
        assert!(machine.is_in_flight());

        assert_eq!(
            machine.record_local_edit(snap("hello"), 1_200),
            DraftScheduleAction::WaitForInFlight
        );

        let follow_up = machine.on_save_ack(&snap("hel"), Some(1));
        assert_eq!(follow_up, Some(snap("hello")));
        assert_eq!(
            compute_draft_sync_runs(&machine.synced().body, &machine.local().body),
            vec![
                run(DraftSyncTone::Synced, "hel"),
                run(DraftSyncTone::Unsynced, "lo"),
            ]
        );

        assert_eq!(machine.on_save_ack(&snap("hello"), Some(2)), None);
        assert!(!machine.has_unsynced_changes());
        assert!(!should_render_body_mirror(
            false,
            &machine.synced().body,
            &machine.local().body
        ));
        assert_eq!(machine.synced_revision(), Some(2));
    }

    #[test]
    fn switching_target_with_in_flight_put_plans_chained_handoff_without_dropping_edits() {
        let mut machine = DraftSyncMachine::new();
        assert_eq!(
            machine.record_local_edit(snap("first"), 100),
            DraftScheduleAction::ScheduleTimerMs(DRAFT_DEBOUNCE_MS)
        );
        assert_eq!(machine.flush_now(), Some(snap("first")));
        assert!(machine.is_in_flight());
        assert_eq!(machine.plan_handoff(), HandoffAction::None);

        assert_eq!(
            machine.record_local_edit(snap("first + more"), 200),
            DraftScheduleAction::WaitForInFlight
        );
        assert_eq!(
            machine.plan_handoff(),
            HandoffAction::ChainAfterInFlight(snap("first + more"))
        );
    }

    #[test]
    fn sync_machine_defers_remote_and_dictation_updates_during_ime_composition() {
        let mut machine = DraftSyncMachine::new();
        let remote_v1 = snap("from phone");
        assert!(machine.apply_remote_snapshot(Some(&remote_v1), Some(1)));
        assert_eq!(machine.local(), &remote_v1);
        assert_eq!(machine.synced(), &remote_v1);
        assert_eq!(machine.synced_revision(), Some(1));

        assert_eq!(machine.set_composing(true), ComposingEndedOutcome::None);
        assert!(!should_render_body_mirror(true, "a", "ab"));
        let remote_v2 = snap("from phone v2");
        assert!(!machine.apply_remote_snapshot(Some(&remote_v2), Some(2)));
        assert_eq!(machine.local().body, "from phone");

        assert_eq!(
            machine.set_composing(false),
            ComposingEndedOutcome::AppliedRemote
        );
        assert_eq!(machine.local().body, "from phone v2");
        assert_eq!(machine.synced_revision(), Some(2));

        assert_eq!(machine.set_composing(true), ComposingEndedOutcome::None);
        assert_eq!(
            machine.apply_server_dictation_body(String::from("from phone v2 spoken"), 3),
            None
        );
        assert_eq!(machine.local().body, "from phone v2");

        assert_eq!(
            machine.set_composing(false),
            ComposingEndedOutcome::AppliedDictation(DictationBodyOutcome {
                body: String::from("from phone v2 spoken"),
                has_unsent_local: false,
            })
        );
        assert_eq!(machine.local().body, "from phone v2 spoken");
        assert_eq!(machine.synced_revision(), Some(3));
    }

    #[test]
    fn apply_server_dictation_body_never_erases_unsent_local_typing() {
        let mut machine = DraftSyncMachine::new();
        assert!(machine.apply_remote_snapshot(Some(&snap("Hello")), Some(1)));
        assert_eq!(
            machine.record_local_edit(snap("Hello!"), 200),
            DraftScheduleAction::ScheduleTimerMs(DRAFT_DEBOUNCE_MS)
        );

        let outcome = machine.apply_server_dictation_body(String::from("Hello world"), 2);
        assert_eq!(
            outcome,
            Some(DictationBodyOutcome {
                body: String::from("Hello world!"),
                has_unsent_local: true,
            })
        );
        assert_eq!(machine.synced().body, "Hello world");
        assert_eq!(machine.local().body, "Hello world!");
        assert_eq!(machine.synced_revision(), Some(2));
        assert!(machine.has_unsynced_changes());

        assert_eq!(
            reconcile_dictation_with_unsent_local("Hello world", "Hi world", "Hello world today"),
            "Hi world today"
        );
    }

    #[test]
    fn sync_machine_reconciles_conflicts_and_stops_retrying_permanent_4xx_errors() {
        let mut machine = DraftSyncMachine::new();
        assert!(machine.apply_remote_snapshot(Some(&snap("old")), Some(3)));
        machine.mark_cleared();
        assert_eq!(machine.synced_revision(), Some(3));

        assert_eq!(
            machine.record_local_edit(snap("next msg"), 100),
            DraftScheduleAction::ScheduleTimerMs(DRAFT_DEBOUNCE_MS)
        );
        assert_eq!(machine.flush_now(), Some(snap("next msg")));

        let resolution = machine.on_save_conflict(None, Some(4), true);
        assert_eq!(resolution, ConflictResolution::RetryLocal(snap("next msg")));
        assert_eq!(machine.synced_revision(), Some(4));

        assert_eq!(machine.on_save_error(500, true), None);
        assert!(!machine.is_in_flight());
        assert!(machine.has_unsynced_changes());

        assert_eq!(machine.flush_now(), Some(snap("next msg")));
        assert_eq!(machine.on_save_error(600, false), Some(1_500));
    }

    fn synced_machine(body: &str, revision: i64) -> DraftSyncMachine {
        let mut machine = DraftSyncMachine::new();
        assert!(machine.apply_remote_snapshot(Some(&snap(body)), Some(revision)));
        machine
    }

    #[test]
    fn fetch_racing_send_clear_never_repastes_acknowledged_draft() {
        let mut machine = DraftSyncMachine::new();
        machine.mark_initialized_empty(None);
        assert_eq!(
            machine.record_local_edit(snap("ship it"), 0),
            DraftScheduleAction::ScheduleTimerMs(DRAFT_DEBOUNCE_MS)
        );
        assert_eq!(machine.on_timer_fired(), Some(snap("ship it")));
        assert_eq!(machine.on_save_ack(&snap("ship it"), Some(5)), None);

        let send = machine.begin_send_clear();
        assert!(!machine.apply_remote_snapshot(Some(&snap("ship it")), Some(5)));
        assert!(machine.local().is_empty());

        assert!(machine.finish_send_clear(send, None));
        assert!(!machine.apply_remote_snapshot(Some(&snap("ship it")), Some(5)));
        assert!(machine.local().is_empty());

        assert!(machine.apply_remote_snapshot(Some(&snap("from phone")), Some(6)));
        assert_eq!(machine.local(), &snap("from phone"));
    }

    #[test]
    fn fetch_racing_detached_put_cleanup_never_repastes_late_saved_draft() {
        let mut machine = synced_machine("ship", 5);
        assert_eq!(
            machine.record_local_edit(snap("ship it"), 0),
            DraftScheduleAction::ScheduleTimerMs(DRAFT_DEBOUNCE_MS)
        );
        assert_eq!(machine.on_timer_fired(), Some(snap("ship it")));

        let send = machine.begin_send_clear();
        let detached_put = machine.track_pending_clear();
        assert!(!machine.apply_remote_snapshot(Some(&snap("ship it")), Some(6)));

        assert!(!machine.finish_send_clear(send, None));
        assert!(!machine.apply_remote_snapshot(Some(&snap("ship it")), Some(6)));

        assert!(machine.finish_send_clear(detached_put, Some(6)));
        assert!(!machine.apply_remote_snapshot(Some(&snap("ship it")), Some(6)));
        assert!(machine.local().is_empty());

        assert!(machine.apply_remote_snapshot(Some(&snap("from phone")), Some(8)));
    }

    #[test]
    fn plain_clear_rejects_cleared_revision() {
        let mut machine = synced_machine("done", 3);
        machine.mark_cleared();
        assert!(!machine.apply_remote_snapshot(Some(&snap("done")), Some(3)));
        assert!(machine.apply_remote_snapshot(Some(&snap("next")), Some(4)));
    }

    #[test]
    fn switching_target_mid_send_leaves_new_target_unaffected() {
        let mut machine = synced_machine("sent in a", 9);
        let send_in_a = machine.begin_send_clear();
        machine.reset();
        assert!(machine.apply_remote_snapshot(Some(&snap("draft in b")), Some(1)));

        let send_in_b = machine.begin_send_clear();
        assert!(!machine.finish_send_clear(send_in_a, Some(9)));
        assert!(!machine.apply_remote_snapshot(Some(&snap("draft in b")), Some(2)));
        assert!(machine.finish_send_clear(send_in_b, None));
        assert!(machine.apply_remote_snapshot(Some(&snap("newer in b")), Some(3)));
    }

    #[test]
    fn save_conflict_against_sent_draft_keeps_local_text_and_never_repastes() {
        let mut emptied = synced_machine("sent", 5);
        let emptied_send = emptied.begin_send_clear();
        assert_eq!(
            emptied.on_save_conflict(Some(&snap("sent")), Some(6), true),
            ConflictResolution::Synced
        );
        assert!(emptied.local().is_empty());
        assert!(emptied.finish_send_clear(emptied_send, None));

        let mut restored = synced_machine("sent", 5);
        let restored_send = restored.begin_send_clear();
        assert_eq!(
            restored.record_local_edit(snap("sent"), 0),
            DraftScheduleAction::ScheduleTimerMs(DRAFT_DEBOUNCE_MS)
        );
        assert_eq!(restored.flush_now(), Some(snap("sent")));
        assert_eq!(
            restored.on_save_conflict(Some(&snap("sent")), Some(6), true),
            ConflictResolution::RetryLocal(snap("sent"))
        );
        assert!(restored.finish_send_clear(restored_send, None));
    }

    #[test]
    fn legacy_local_draft_decoding_and_snapshot_merging_preserve_existing_content() {
        let decoded = decode_legacy_local_draft(
            Some("legacy body"),
            Some(
                r#"{"quotes":["q1","q1","q2"],"attachments":[{"scope_id":"p1","server_id":"att-1","file_name":"a.png","server_name":"a.png","size_bytes":10,"is_image":true}]}"#,
            ),
        );
        assert_eq!(
            decoded,
            Some(DraftSnapshot {
                body: String::from("legacy body"),
                title: None,
                attachment_ids: vec![String::from("att-1")],
                quotes: quotes_to_dtos(&[String::from("q1"), String::from("q2")]),
            })
        );

        let merged = merge_draft_snapshots(
            &DraftSnapshot {
                body: String::from("existing target"),
                title: None,
                attachment_ids: vec![String::from("att-existing")],
                quotes: quotes_to_dtos(&[String::from("existing quote")]),
            },
            &DraftSnapshot {
                body: String::from("restored failed"),
                title: None,
                attachment_ids: vec![String::from("att-restored"), String::from("att-existing")],
                quotes: quotes_to_dtos(&[
                    String::from("restored quote"),
                    String::from("existing quote"),
                ]),
            },
            true,
        );
        assert_eq!(merged.body, "restored failed\n\nexisting target");
        assert_eq!(merged.attachment_ids, vec!["att-restored", "att-existing"]);
        assert_eq!(merged.quotes.len(), 2);
    }
}
