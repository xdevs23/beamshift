// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::rc::Rc;
use std::task::{Poll, Waker};

use beamshift_contracts::{
    DraftScopeKindWire, ManagerAttachmentUploadResponse, PutServerDraftRequest, ServerDraftDto,
    ServerDraftQuoteDto,
};
use leptos::html::{Div, Textarea};
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::spawn_local;
use web_sys::{HtmlElement, HtmlTextAreaElement, KeyboardEvent, Window};

use crate::api;
use crate::chat_role::ChatSurfaceRole;

pub const DRAFT_DEBOUNCE_MS: u64 = 250;
pub const DRAFT_MAX_WAIT_MS: u64 = 1_000;
const DRAFT_RETRY_DELAY_MS: u64 = 1_500;

#[derive(Clone, Copy)]
pub struct DraftsRev(pub ReadSignal<u64>);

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

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DraftSyncTarget {
    pub project_id: String,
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
            project_id: project_id.into(),
            scope_kind,
            target_id: target_id.into(),
        }
    }

    #[must_use]
    pub fn for_chat(role: ChatSurfaceRole, project_id: &str, conversation_id: Option<i64>) -> Self {
        Self::new(
            project_id,
            chat_draft_scope(role),
            chat_draft_target_id(conversation_id),
        )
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
    pub fn for_board_task(project_id: &str, task_id: Option<i64>) -> Self {
        let target_id = match task_id {
            Some(id) => id.to_string(),
            None => String::from("new"),
        };
        Self::new(project_id, DraftScopeKindWire::BoardTask, target_id)
    }
}

#[must_use]
pub const fn chat_draft_scope(role: ChatSurfaceRole) -> DraftScopeKindWire {
    match role {
        ChatSurfaceRole::Manager => DraftScopeKindWire::ManagerChat,
        ChatSurfaceRole::CodingSession => DraftScopeKindWire::CodingChat,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftScheduleAction {
    CancelTimers,
    WaitForInFlight,
    ScheduleTimerMs(u64),
    FlushNow(DraftSnapshot),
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
}

impl DraftSyncMachine {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        *self = Self::default();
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
    pub const fn is_in_flight(&self) -> bool {
        self.in_flight.is_some()
    }

    #[cfg(test)]
    #[must_use]
    pub fn has_unsynced_changes(&self) -> bool {
        self.local != self.synced
    }

    #[cfg(test)]
    #[must_use]
    pub fn has_unsynced_body(&self) -> bool {
        has_unsynced_text(&self.synced.body, &self.local.body)
    }

    pub const fn set_composing(&mut self, composing: bool) {
        self.is_composing = composing;
    }

    #[cfg(test)]
    #[must_use]
    pub fn should_render_body_mirror(&self) -> bool {
        !self.is_composing && self.has_unsynced_body()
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
            self.synced_revision = server_revision;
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

    pub fn apply_server_dictation_body(&mut self, body: String, revision: i64) -> bool {
        if self.initialized
            && self
                .synced_revision
                .is_some_and(|current_rev| revision < current_rev)
        {
            return false;
        }
        self.synced.body.clone_from(&body);
        self.local.body = body;
        self.synced_revision = Some(revision);
        self.initialized = true;
        if self.local == self.synced {
            self.dirty_since_ms = None;
            self.last_edit_ms = None;
        }
        true
    }

    pub fn on_save_error(&mut self, now_ms: u64) -> Option<u64> {
        self.in_flight = None;
        if self.local == self.synced {
            self.dirty_since_ms = None;
            self.last_edit_ms = None;
            None
        } else {
            self.dirty_since_ms = Some(now_ms);
            self.last_edit_ms = Some(now_ms);
            Some(DRAFT_RETRY_DELAY_MS)
        }
    }

    pub fn apply_remote_snapshot(&mut self, remote: Option<(&DraftSnapshot, i64)>) -> bool {
        if self.in_flight.is_some() || self.local != self.synced {
            return false;
        }
        if let Some((snapshot, revision)) = remote {
            let normalized = snapshot.clone().normalized();
            if self.initialized
                && let Some(current_rev) = self.synced_revision
            {
                if revision < current_rev {
                    return false;
                }
                if revision == current_rev && self.synced == normalized {
                    return false;
                }
            }
            self.synced = normalized.clone();
            self.local = normalized;
            self.synced_revision = Some(revision);
            self.initialized = true;
            true
        } else {
            if !self.initialized {
                self.initialized = true;
                return false;
            }
            if self.synced.is_empty() && self.synced_revision.is_none() {
                return false;
            }
            self.synced = DraftSnapshot::default();
            self.local = DraftSnapshot::default();
            self.synced_revision = None;
            true
        }
    }

    pub fn mark_cleared(&mut self) {
        self.local = DraftSnapshot::default();
        self.synced = DraftSnapshot::default();
        self.synced_revision = None;
        self.in_flight = None;
        self.dirty_since_ms = None;
        self.last_edit_ms = None;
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

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteDraftUpdate {
    pub snapshot: DraftSnapshot,
    pub attachments: Vec<ManagerAttachmentUploadResponse>,
}

type RemoteHookFn = Rc<dyn Fn(Option<RemoteDraftUpdate>)>;

#[derive(Clone, Copy)]
pub struct DraftSyncController {
    machine: StoredValue<Rc<RefCell<DraftSyncMachine>>, LocalStorage>,
    flush_waiters: StoredValue<Rc<RefCell<Vec<Waker>>>, LocalStorage>,
    timer: StoredValue<DraftDebounceTimer, LocalStorage>,
    generation: StoredValue<u64>,
    active_target: StoredValue<Option<DraftSyncTarget>>,
    local_body: RwSignal<String>,
    synced_body: RwSignal<String>,
    local_title: RwSignal<String>,
    synced_title: RwSignal<String>,
    is_composing: RwSignal<bool>,
    on_remote: StoredValue<Option<RemoteHookFn>, LocalStorage>,
}

impl DraftSyncController {
    #[must_use]
    pub fn new(target: Memo<Option<DraftSyncTarget>>) -> Self {
        let controller = Self {
            machine: StoredValue::new_local(Rc::new(RefCell::new(DraftSyncMachine::new()))),
            flush_waiters: StoredValue::new_local(Rc::new(RefCell::new(Vec::new()))),
            timer: StoredValue::new_local(DraftDebounceTimer::new()),
            generation: StoredValue::new(0_u64),
            active_target: StoredValue::new(None),
            local_body: RwSignal::new(String::new()),
            synced_body: RwSignal::new(String::new()),
            local_title: RwSignal::new(String::new()),
            synced_title: RwSignal::new(String::new()),
            is_composing: RwSignal::new(false),
            on_remote: StoredValue::new_local(None),
        };
        let drafts_rev = use_context::<DraftsRev>().map(|ctx| ctx.0);
        let target_effect = Effect::new(move |prev_target: Option<Option<DraftSyncTarget>>| {
            let next_target = target.get();
            let previous = prev_target.flatten();
            if next_target != previous {
                controller.switch_target(previous, next_target.clone());
            }
            next_target
        });
        let ws_effect = Effect::new(move |prev_rev: Option<u64>| {
            let rev = drafts_rev.map_or(0, |sig| sig.get());
            if prev_rev.is_some() && prev_rev != Some(rev) {
                controller.fetch_remote_current();
            }
            rev
        });
        on_cleanup(move || {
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
        if let Some(cell) = self.machine.try_with_value(Rc::clone) {
            cell.borrow_mut().set_composing(composing);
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

    pub fn apply_server_dictation_body(self, body: String, revision: i64) -> bool {
        let Some(cell) = self.machine.try_with_value(Rc::clone) else {
            return false;
        };
        let (applied, should_cancel) = {
            let mut machine = cell.borrow_mut();
            let applied = machine.apply_server_dictation_body(body, revision);
            let should_cancel = applied && machine.local() == machine.synced();
            (applied, should_cancel)
        };
        if applied {
            if should_cancel {
                self.cancel_timer();
            }
            self.sync_signals_from_machine(&cell.borrow());
        }
        applied
    }

    pub async fn flush_and_wait(self) -> Option<i64> {
        self.cancel_timer();
        let target = self.active_target.try_get_value().flatten()?;
        let epoch = self.generation.try_get_value().unwrap_or(0);
        self.wait_until_idle(epoch).await;
        if self.generation.try_get_value() != Some(epoch) {
            return self.synced_revision();
        }
        let payload = self
            .machine
            .try_with_value(|cell| cell.borrow_mut().flush_now())
            .flatten();
        if let Some(first_payload) = payload {
            self.run_put_loop(target, epoch, first_payload).await;
        }
        self.synced_revision()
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
        self.cancel_timer();
        let target = self.active_target.try_get_value().flatten();
        if let Some(cell) = self.machine.try_with_value(Rc::clone) {
            cell.borrow_mut().mark_cleared();
            self.sync_signals_from_machine(&cell.borrow());
        }
        self.wake_flush_waiters();
        if send_delete && let Some(target) = target {
            delete_server_draft_bg(target);
        }
    }

    fn switch_target(self, previous: Option<DraftSyncTarget>, next: Option<DraftSyncTarget>) {
        self.cancel_timer();
        if let Some(prev_target) = previous
            && let Some(cell) = self.machine.try_with_value(Rc::clone)
            && let Some(pending) = cell.borrow_mut().flush_now()
        {
            persist_server_draft_bg(prev_target, pending);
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
        if let Some(cell) = self.machine.try_with_value(Rc::clone) {
            cell.borrow_mut().reset();
            self.sync_signals_from_machine(&cell.borrow());
        }
        self.wake_flush_waiters();
        if let Some(target) = next {
            self.spawn_fetch(target, next_epoch);
        }
    }

    fn fetch_remote_current(self) {
        let Some(target) = self.active_target.try_get_value().flatten() else {
            return;
        };
        let epoch = self.generation.try_get_value().unwrap_or(0);
        self.spawn_fetch(target, epoch);
    }

    fn spawn_fetch(self, target: DraftSyncTarget, epoch: u64) {
        spawn_local(async move {
            let Ok(fetched) =
                api::fetch_server_draft(&target.project_id, target.scope_kind, &target.target_id)
                    .await
            else {
                return;
            };
            if self.generation.try_get_value() != Some(epoch) {
                return;
            }
            let Some(cell) = self.machine.try_with_value(Rc::clone) else {
                return;
            };
            let remote_snapshot = fetched.as_ref().map(DraftSnapshot::from_dto);
            let remote_arg = remote_snapshot
                .as_ref()
                .zip(fetched.as_ref().map(|dto| dto.revision));
            let applied = cell.borrow_mut().apply_remote_snapshot(remote_arg);
            if applied {
                self.sync_signals_from_machine(&cell.borrow());
                let update =
                    fetched
                        .zip(remote_snapshot)
                        .map(|(dto, snapshot)| RemoteDraftUpdate {
                            snapshot,
                            attachments: dto.attachments,
                        });
                if let Some(Some(hook)) = self.on_remote.try_with_value(Clone::clone) {
                    hook(update);
                }
            }
        });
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
        let Some(target) = self.active_target.try_get_value().flatten() else {
            return;
        };
        let Some(cell) = self.machine.try_with_value(Rc::clone) else {
            return;
        };
        if let Some(pending) = cell.borrow_mut().flush_now() {
            persist_server_draft_bg(target, pending);
        }
    }

    fn spawn_put(self, target: DraftSyncTarget, epoch: u64, first_payload: DraftSnapshot) {
        spawn_local(async move {
            self.run_put_loop(target, epoch, first_payload).await;
        });
    }

    async fn run_put_loop(self, target: DraftSyncTarget, epoch: u64, first_payload: DraftSnapshot) {
        let mut current = first_payload;
        loop {
            let request = PutServerDraftRequest {
                scope_kind: target.scope_kind,
                target_id: target.target_id.clone(),
                body: current.body.clone(),
                title: current.title.clone(),
                attachment_ids: current.attachment_ids.clone(),
                quotes: current.quotes.clone(),
            };
            if let Ok(saved) = api::put_server_draft(&target.project_id, &request).await {
                if self.generation.try_get_value() != Some(epoch) {
                    break;
                }
                let Some(cell) = self.machine.try_with_value(Rc::clone) else {
                    break;
                };
                let server_rev = saved.as_ref().map(|dto| dto.revision);
                let next = cell.borrow_mut().on_save_ack(&current, server_rev);
                self.sync_signals_from_machine(&cell.borrow());
                match next {
                    Some(follow_up) => current = follow_up,
                    None => break,
                }
            } else {
                if self.generation.try_get_value() != Some(epoch) {
                    break;
                }
                let Some(cell) = self.machine.try_with_value(Rc::clone) else {
                    break;
                };
                let retry_delay = cell.borrow_mut().on_save_error(now_millis_monotonic());
                if let Some(delay_ms) = retry_delay {
                    self.arm_timer(delay_ms, target.clone(), epoch);
                }
                break;
            }
        }
        self.wake_flush_waiters();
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

pub fn persist_server_draft_bg(target: DraftSyncTarget, snapshot: DraftSnapshot) {
    if target.project_id.is_empty() || target.target_id.is_empty() {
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
        };
        if let Err(err) = api::put_server_draft(&target.project_id, &request).await {
            leptos::logging::warn!("background draft save failed: {err}");
        }
    });
}

pub fn delete_server_draft_bg(target: DraftSyncTarget) {
    if target.project_id.is_empty() || target.target_id.is_empty() {
        return;
    }
    spawn_local(async move {
        if let Err(err) =
            api::delete_server_draft(&target.project_id, target.scope_kind, &target.target_id).await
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
        !is_composing.get()
            && runs.with(|list| list.iter().any(|run| run.tone == DraftSyncTone::Unsynced))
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
    on_cleanup(move || sync_effect.stop());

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
        !is_composing.get() && has_unsynced_text(&synced_text.get(), &local_text.get())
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
        DRAFT_DEBOUNCE_MS, DRAFT_MAX_WAIT_MS, DraftScheduleAction, DraftSnapshot, DraftSyncMachine,
        DraftSyncRun, DraftSyncTone, compute_draft_sync_runs, has_unsynced_text,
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
        assert!(machine.has_unsynced_body());
        assert!(machine.should_render_body_mirror());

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
        assert!(!machine.should_render_body_mirror());
        assert_eq!(machine.synced_revision(), Some(2));
    }

    #[test]
    fn sync_machine_reconciles_remote_ws_only_when_clean_and_suspends_mirror_during_ime() {
        let mut machine = DraftSyncMachine::new();
        let remote_v1 = snap("from phone");
        assert!(machine.apply_remote_snapshot(Some((&remote_v1, 1))));
        assert_eq!(machine.local(), &remote_v1);
        assert_eq!(machine.synced(), &remote_v1);
        assert_eq!(machine.synced_revision(), Some(1));

        let _ = machine.record_local_edit(snap("from phone + desktop"), 500);
        let remote_v2 = snap("from phone edited");
        assert!(!machine.apply_remote_snapshot(Some((&remote_v2, 2))));
        assert_eq!(machine.local().body, "from phone + desktop");

        assert!(machine.should_render_body_mirror());
        machine.set_composing(true);
        assert!(!machine.should_render_body_mirror());
        machine.set_composing(false);
        assert!(machine.should_render_body_mirror());

        let flushed = machine.flush_now();
        assert_eq!(flushed, Some(snap("from phone + desktop")));
        assert!(!machine.apply_remote_snapshot(Some((&remote_v2, 3))));
        assert_eq!(
            machine.on_save_ack(&snap("from phone + desktop"), Some(4)),
            None
        );

        let stale = snap("stale");
        assert!(!machine.apply_remote_snapshot(Some((&stale, 3))));
        let newer = snap("newer from phone");
        assert!(machine.apply_remote_snapshot(Some((&newer, 5))));
        assert_eq!(machine.local().body, "newer from phone");

        assert!(machine.apply_remote_snapshot(None));
        assert!(machine.local().is_empty());
        assert_eq!(machine.synced_revision(), None);
    }

    #[test]
    fn server_dictation_body_updates_synced_without_unsynced_residue_and_guards_stale_ack() {
        let mut machine = DraftSyncMachine::new();
        let initial = DraftSnapshot {
            body: String::from("Hello"),
            title: None,
            attachment_ids: vec![String::from("att-1")],
            quotes: Vec::new(),
        };
        assert_eq!(
            machine.record_local_edit(initial.clone(), 100),
            DraftScheduleAction::ScheduleTimerMs(DRAFT_DEBOUNCE_MS)
        );
        let sent = machine.flush_now();
        assert_eq!(sent, Some(initial.clone()));
        assert!(machine.is_in_flight());

        assert!(machine.apply_server_dictation_body(String::from("Hello world"), 3));
        assert_eq!(machine.local().body, "Hello world");
        assert_eq!(machine.synced().body, "Hello world");
        assert_eq!(machine.local().attachment_ids, vec!["att-1"]);
        assert_eq!(machine.synced_revision(), Some(3));
        assert!(!machine.has_unsynced_body());
        assert!(!machine.should_render_body_mirror());

        assert!(!machine.apply_server_dictation_body(String::from("stale"), 2));
        assert_eq!(machine.local().body, "Hello world");

        assert_eq!(machine.on_save_ack(&initial, Some(2)), None);
        assert_eq!(machine.synced().body, "Hello world");
        assert_eq!(machine.synced_revision(), Some(3));
        assert!(!machine.has_unsynced_body());
    }
}
