// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::spawn_local;
use web_sys::Window;

use crate::api::ClientApiError;
use crate::icons::IconCheck;

pub const AUTO_SAVE_DEBOUNCE_MS: i32 = 800;
const SAVED_CLEAR_MS: i32 = 1_800;

struct PendingTimeout {
    window: Window,
    id: i32,
    closure: Closure<dyn FnMut()>,
}

impl PendingTimeout {
    fn cancel(self) {
        self.window.clear_timeout_with_handle(self.id);
        drop(self.closure);
    }
}

struct DebounceTimer {
    pending: Option<PendingTimeout>,
}

impl DebounceTimer {
    const fn new() -> Self {
        Self { pending: None }
    }

    fn cancel(&mut self) {
        if let Some(active) = self.pending.take() {
            active.cancel();
        }
    }

    fn arm(&mut self, delay_ms: i32, on_fire: impl FnOnce() + 'static) {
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
        match window.set_timeout_with_callback_and_timeout_and_arguments_0(
            closure.as_ref().unchecked_ref(),
            delay_ms,
        ) {
            Ok(id) => {
                self.pending = Some(PendingTimeout {
                    window,
                    id,
                    closure,
                });
            }
            Err(err) => web_sys::console::warn_2(&"autosave timer failed".into(), &err),
        }
    }
}

impl Drop for DebounceTimer {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveFailure {
    EmptyTitle,
    Request(ClientApiError),
}

impl SaveFailure {
    pub fn message(&self) -> String {
        match self {
            Self::EmptyTitle => String::from("Title cannot be empty."),
            Self::Request(err) => err.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveState {
    Idle,
    Saving,
    Saved,
    Failed(SaveFailure),
}

impl SaveState {
    pub const fn is_saving(&self) -> bool {
        matches!(self, Self::Saving)
    }

    pub fn failure_message(&self) -> Option<String> {
        match self {
            Self::Failed(failure) => Some(failure.message()),
            Self::Idle | Self::Saving | Self::Saved => None,
        }
    }
}

fn schedule_saved_reset(state: RwSignal<SaveState>) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let reset = Closure::once_into_js(move || {
        if !state.is_disposed() && state.get_untracked() == SaveState::Saved {
            state.set(SaveState::Idle);
        }
    });
    if let Err(err) = window.set_timeout_with_callback_and_timeout_and_arguments_0(
        reset.unchecked_ref(),
        SAVED_CLEAR_MS,
    ) {
        web_sys::console::warn_2(&"saved indicator reset failed".into(), &err);
    }
}

pub fn run_save<T: 'static>(
    state: RwSignal<SaveState>,
    request: impl Future<Output = Result<T, ClientApiError>> + 'static,
) {
    run_save_with_effects(state, |_| {}, |_| {}, request);
}

pub fn run_save_with_effects<T: 'static>(
    state: RwSignal<SaveState>,
    on_saved: impl FnOnce(T) + 'static,
    on_error: impl FnOnce(ClientApiError) + 'static,
    request: impl Future<Output = Result<T, ClientApiError>> + 'static,
) {
    if !state.is_disposed() {
        state.set(SaveState::Saving);
    }
    spawn_local(async move {
        match request.await {
            Ok(value) => {
                on_saved(value);
                if !state.is_disposed() {
                    state.set(SaveState::Saved);
                    schedule_saved_reset(state);
                }
            }
            Err(err) => {
                if !state.is_disposed() {
                    state.set(SaveState::Failed(SaveFailure::Request(err.clone())));
                }
                on_error(err);
            }
        }
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextRule {
    RequiredTitle,
    OptionalTitle,
    FreeText,
}

impl TextRule {
    pub fn normalize(self, text: &str) -> Option<String> {
        match self {
            Self::RequiredTitle => {
                let trimmed = text.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            }
            Self::OptionalTitle => Some(text.trim().to_owned()),
            Self::FreeText => Some(text.to_owned()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveDispatch {
    NoOp,
    Queued,
    Start(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveCompletion {
    Drained,
    StartNext(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SingleFlightSaveState {
    in_flight: Option<String>,
    queued: Option<String>,
}

impl SingleFlightSaveState {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            in_flight: None,
            queued: None,
        }
    }

    #[must_use]
    pub const fn is_in_flight(&self) -> bool {
        self.in_flight.is_some()
    }

    pub fn submit(&mut self, normalized: String, server_value: &str) -> SaveDispatch {
        let effective_target = self.in_flight.as_deref().unwrap_or(server_value);
        if normalized == effective_target {
            self.queued = None;
            return SaveDispatch::NoOp;
        }
        if self.in_flight.is_some() {
            self.queued = Some(normalized);
            return SaveDispatch::Queued;
        }
        self.in_flight = Some(normalized.clone());
        self.queued = None;
        SaveDispatch::Start(normalized)
    }

    pub fn on_success(&mut self, saved_value: &str) -> SaveCompletion {
        self.in_flight = None;
        if let Some(next) = self.queued.take()
            && next != saved_value
        {
            self.in_flight = Some(next.clone());
            return SaveCompletion::StartNext(next);
        }
        SaveCompletion::Drained
    }

    pub fn on_failure(&mut self) {
        self.in_flight = None;
        self.queued = None;
    }

    pub fn revert(&mut self, server_value: &str) -> SaveDispatch {
        if self.in_flight.is_some() {
            if self.in_flight.as_deref() == Some(server_value) {
                self.queued = None;
                SaveDispatch::NoOp
            } else {
                self.queued = Some(server_value.to_owned());
                SaveDispatch::Queued
            }
        } else {
            self.queued = None;
            SaveDispatch::NoOp
        }
    }

    pub fn cancel(&mut self) {
        self.queued = None;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TextEdit {
    Synced,
    Typing(String),
    PendingServer(String),
    Rejected(String),
}

type BoxSaveFuture = Pin<Box<dyn Future<Output = Result<(), ClientApiError>>>>;
type SaveTaskFn = Rc<dyn Fn(String) -> BoxSaveFuture>;
type DrainedHookFn = Rc<dyn Fn()>;
type ErrorHookFn = Rc<dyn Fn(ClientApiError)>;

#[derive(Clone, Copy)]
pub struct SyncedText {
    server: Signal<String>,
    edit: RwSignal<TextEdit>,
    rule: TextRule,
    save_state: RwSignal<SaveState>,
    flight: StoredValue<Rc<RefCell<SingleFlightSaveState>>, LocalStorage>,
    save_fn: StoredValue<SaveTaskFn, LocalStorage>,
    on_drained: Option<StoredValue<DrainedHookFn, LocalStorage>>,
    on_error: Option<StoredValue<ErrorHookFn, LocalStorage>>,
    timer: StoredValue<DebounceTimer, LocalStorage>,
    suppressed: RwSignal<bool>,
}

impl SyncedText {
    pub fn new<F>(
        server: Signal<String>,
        rule: TextRule,
        save_state: RwSignal<SaveState>,
        save: impl Fn(String) -> F + 'static,
    ) -> Self
    where
        F: Future<Output = Result<(), ClientApiError>> + 'static,
    {
        let boxed: SaveTaskFn = Rc::new(move |value| Box::pin(save(value)));
        Self {
            server,
            edit: RwSignal::new(TextEdit::Synced),
            rule,
            save_state,
            flight: StoredValue::new_local(Rc::new(RefCell::new(SingleFlightSaveState::new()))),
            save_fn: StoredValue::new_local(boxed),
            on_drained: None,
            on_error: None,
            timer: StoredValue::new_local(DebounceTimer::new()),
            suppressed: RwSignal::new(false),
        }
    }

    #[must_use]
    pub fn with_on_drained(mut self, callback: impl Fn() + 'static) -> Self {
        self.on_drained = Some(StoredValue::new_local(Rc::new(callback) as DrainedHookFn));
        self
    }

    #[must_use]
    pub fn with_on_error(mut self, callback: impl Fn(ClientApiError) + 'static) -> Self {
        self.on_error = Some(StoredValue::new_local(Rc::new(callback) as ErrorHookFn));
        self
    }

    pub fn shown(self) -> String {
        self.edit.with(|edit| match edit {
            TextEdit::Synced => self.server.get(),
            TextEdit::Typing(draft)
            | TextEdit::PendingServer(draft)
            | TextEdit::Rejected(draft) => draft.clone(),
        })
    }

    pub fn synced_value(self) -> String {
        self.server.get()
    }

    pub fn hydrate_draft(self, draft: String) {
        if self.edit.is_disposed() {
            return;
        }
        let is_clean = self
            .edit
            .with_untracked(|edit| matches!(edit, TextEdit::Synced));
        if is_clean && self.server.get_untracked() != draft {
            self.edit.set(TextEdit::Typing(draft));
        }
    }

    pub fn is_rejected(self) -> bool {
        self.edit.with(|edit| matches!(edit, TextEdit::Rejected(_)))
    }

    pub fn is_in_flight(self) -> bool {
        self.flight
            .try_with_value(|cell| cell.borrow().is_in_flight())
            .unwrap_or(false)
    }

    pub fn matches_server_idle(self, raw: &str) -> bool {
        if self.is_in_flight() {
            return false;
        }
        let Some(server_now) = self.server.try_get_untracked() else {
            return false;
        };
        self.rule.normalize(raw).as_deref() == Some(server_now.as_str())
    }

    pub fn focus(self) {
        let already_typing = self
            .edit
            .with_untracked(|edit| matches!(edit, TextEdit::Typing(_)));
        if already_typing {
            return;
        }
        let current = self.shown();
        self.edit.set(TextEdit::Typing(current));
    }

    pub fn input(self, text: String) {
        if !self.save_state.is_disposed()
            && self
                .save_state
                .with_untracked(|state| matches!(state, SaveState::Failed(_)))
        {
            self.save_state.set(SaveState::Idle);
        }
        self.edit.set(TextEdit::Typing(text));
    }

    pub fn schedule_autosave(self) {
        if self.suppressed.is_disposed() || self.suppressed.get_untracked() {
            return;
        }
        self.timer.update_value(|timer| {
            timer.arm(AUTO_SAVE_DEBOUNCE_MS, move || {
                self.run_debounced_commit();
            });
        });
    }

    pub fn cancel_autosave(self) {
        if !self.timer.is_disposed() {
            self.timer.update_value(DebounceTimer::cancel);
        }
    }

    pub fn cancel_pending(self) {
        self.cancel_autosave();
        if !self.suppressed.is_disposed() {
            self.suppressed.set(true);
        }
        if let Some(cell) = self.flight.try_with_value(Rc::clone) {
            cell.borrow_mut().cancel();
        }
    }

    pub fn resume_pending(self) {
        if !self.suppressed.is_disposed() {
            self.suppressed.set(false);
        }
    }

    pub fn revert(self) {
        self.cancel_autosave();
        if self.edit.is_disposed() {
            return;
        }
        let server_now = self.server.get_untracked();
        let dispatch = self
            .flight
            .try_with_value(|cell| cell.borrow_mut().revert(&server_now));
        match dispatch {
            Some(SaveDispatch::Queued) => {
                self.edit.set(TextEdit::PendingServer(server_now));
            }
            Some(SaveDispatch::NoOp | SaveDispatch::Start(_)) | None => {
                self.edit.set(TextEdit::Synced);
            }
        }
        if !self.save_state.is_disposed()
            && matches!(self.save_state.get_untracked(), SaveState::Failed(_))
        {
            self.save_state.set(SaveState::Idle);
        }
    }

    fn run_debounced_commit(self) {
        if self.edit.is_disposed() || self.suppressed.get_untracked() {
            return;
        }
        let TextEdit::Typing(draft) = self.edit.get_untracked() else {
            return;
        };
        let Some(normalized) = self.rule.normalize(&draft) else {
            return;
        };
        let server_now = self.server.get_untracked();
        let dispatch = self
            .flight
            .try_with_value(|cell| cell.borrow_mut().submit(normalized, &server_now));
        if let Some(SaveDispatch::Start(value)) = dispatch {
            self.spawn_single_flight(value);
        }
    }

    pub fn commit(self) {
        self.cancel_autosave();
        if self.edit.is_disposed() || self.suppressed.get_untracked() {
            return;
        }
        let TextEdit::Typing(draft) = self.edit.get_untracked() else {
            return;
        };
        let server_now = self.server.get_untracked();
        match self.rule.normalize(&draft) {
            None => {
                self.edit.set(TextEdit::Rejected(draft));
                self.save_state
                    .set(SaveState::Failed(SaveFailure::EmptyTitle));
            }
            Some(normalized) => {
                let Some(cell) = self.flight.try_with_value(Rc::clone) else {
                    return;
                };
                let (dispatch, in_flight) = {
                    let mut state = cell.borrow_mut();
                    let dispatch = state.submit(normalized.clone(), &server_now);
                    (dispatch, state.is_in_flight())
                };
                match dispatch {
                    SaveDispatch::NoOp => {
                        if in_flight {
                            self.edit.set(TextEdit::PendingServer(normalized));
                        } else {
                            self.edit.set(TextEdit::Synced);
                            if matches!(self.save_state.get_untracked(), SaveState::Failed(_)) {
                                self.save_state.set(SaveState::Idle);
                            }
                        }
                    }
                    SaveDispatch::Queued => {
                        self.edit.set(TextEdit::PendingServer(normalized));
                    }
                    SaveDispatch::Start(value) => {
                        self.edit.set(TextEdit::PendingServer(value.clone()));
                        self.spawn_single_flight(value);
                    }
                }
            }
        }
    }

    fn spawn_single_flight(self, first_value: String) {
        let Some(flight) = self.flight.try_with_value(Rc::clone) else {
            return;
        };
        let Some(save_fn) = self.save_fn.try_with_value(Rc::clone) else {
            return;
        };
        let on_drained = self
            .on_drained
            .and_then(|hook| hook.try_with_value(Rc::clone));
        let on_error = self
            .on_error
            .and_then(|hook| hook.try_with_value(Rc::clone));
        let edit = self.edit;
        let save_state = self.save_state;
        let rule = self.rule;

        if !save_state.is_disposed() {
            save_state.set(SaveState::Saving);
        }

        spawn_local(async move {
            let mut current = first_value;
            loop {
                match save_fn(current.clone()).await {
                    Ok(()) => {
                        let completion = flight.borrow_mut().on_success(&current);
                        match completion {
                            SaveCompletion::StartNext(next) => {
                                current = next;
                            }
                            SaveCompletion::Drained => {
                                if !edit.is_disposed() {
                                    if matches!(edit.get_untracked(), TextEdit::PendingServer(_)) {
                                        edit.set(TextEdit::Synced);
                                    }
                                    let matches_saved = match edit.get_untracked() {
                                        TextEdit::Synced => true,
                                        TextEdit::Typing(draft) => {
                                            rule.normalize(&draft).as_deref()
                                                == Some(current.as_str())
                                        }
                                        TextEdit::PendingServer(_) | TextEdit::Rejected(_) => false,
                                    };
                                    if matches_saved && let Some(drained) = &on_drained {
                                        drained();
                                    }
                                }
                                if !save_state.is_disposed() {
                                    save_state.set(SaveState::Saved);
                                    schedule_saved_reset(save_state);
                                }
                                break;
                            }
                        }
                    }
                    Err(err) => {
                        flight.borrow_mut().on_failure();
                        if !edit.is_disposed()
                            && let TextEdit::PendingServer(target) = edit.get_untracked()
                        {
                            edit.set(TextEdit::Typing(target));
                        }
                        if !save_state.is_disposed() {
                            save_state.set(SaveState::Failed(SaveFailure::Request(err.clone())));
                        }
                        if let Some(notify) = &on_error {
                            notify(err);
                        }
                        break;
                    }
                }
            }
        });
    }
}

#[component]
pub fn SaveIndicator(state: RwSignal<SaveState>) -> impl IntoView {
    view! {
        <span class="inline-flex items-center gap-1 text-[11.8px] font-[520] text-text-muted whitespace-nowrap min-h-5" aria-live="polite">
            {move || match state.get() {
                SaveState::Idle | SaveState::Failed(_) => ().into_any(),
                SaveState::Saving => view! {
                    <span class="bs-shimmer-live">"Saving…"</span>
                }
                .into_any(),
                SaveState::Saved => view! {
                    <span class="inline-flex items-center gap-1 text-done">
                        <IconCheck class="!w-3 !h-3 [stroke-width:2]" />
                        <span>"Saved"</span>
                    </span>
                }
                .into_any(),
            }}
        </span>
    }
}

#[component]
pub fn SaveError(state: RwSignal<SaveState>) -> impl IntoView {
    view! {
        {move || state.with(SaveState::failure_message).map(|message| view! {
            <p class="text-[12.5px] text-danger-text" role="alert">{message}</p>
        })}
    }
}

#[cfg(test)]
mod tests {
    use super::{SaveCompletion, SaveDispatch, SingleFlightSaveState, TextRule};

    #[test]
    fn text_rule_normalizes_required_optional_and_free_text() {
        assert_eq!(TextRule::RequiredTitle.normalize(""), None);
        assert_eq!(TextRule::RequiredTitle.normalize("   \n "), None);
        assert_eq!(
            TextRule::RequiredTitle.normalize("  Milestone  "),
            Some(String::from("Milestone"))
        );

        assert_eq!(TextRule::OptionalTitle.normalize(""), Some(String::new()));
        assert_eq!(
            TextRule::OptionalTitle.normalize("   \t "),
            Some(String::new())
        );
        assert_eq!(
            TextRule::OptionalTitle.normalize("  Task title  "),
            Some(String::from("Task title"))
        );

        assert_eq!(
            TextRule::FreeText.normalize("  notes  "),
            Some(String::from("  notes  "))
        );
    }

    #[test]
    fn single_flight_queues_undo_back_to_stale_server_value_while_in_flight() {
        let mut state = SingleFlightSaveState::new();
        assert_eq!(
            state.submit(String::from("AB"), ""),
            SaveDispatch::Start(String::from("AB"))
        );
        assert!(state.is_in_flight());

        assert_eq!(state.submit(String::new(), ""), SaveDispatch::Queued);

        assert_eq!(
            state.on_success("AB"),
            SaveCompletion::StartNext(String::new())
        );
        assert!(state.is_in_flight());

        assert_eq!(state.on_success(""), SaveCompletion::Drained);
        assert!(!state.is_in_flight());
    }

    #[test]
    fn single_flight_coalesces_sequential_edits_without_parallel_overlap() {
        let mut state = SingleFlightSaveState::new();
        assert_eq!(
            state.submit(String::from("A"), "Initial"),
            SaveDispatch::Start(String::from("A"))
        );
        assert_eq!(
            state.submit(String::from("AB"), "Initial"),
            SaveDispatch::Queued
        );
        assert_eq!(
            state.submit(String::from("ABC"), "Initial"),
            SaveDispatch::Queued
        );

        assert_eq!(
            state.on_success("A"),
            SaveCompletion::StartNext(String::from("ABC"))
        );
        assert!(state.is_in_flight());

        assert_eq!(state.on_success("ABC"), SaveCompletion::Drained);
        assert!(!state.is_in_flight());
    }

    #[test]
    fn single_flight_clears_queue_when_redoing_back_to_in_flight_target() {
        let mut state = SingleFlightSaveState::new();
        assert_eq!(
            state.submit(String::from("AB"), "Initial"),
            SaveDispatch::Start(String::from("AB"))
        );
        assert_eq!(
            state.submit(String::from("A"), "Initial"),
            SaveDispatch::Queued
        );
        assert_eq!(
            state.submit(String::from("AB"), "Initial"),
            SaveDispatch::NoOp
        );
        assert_eq!(state.on_success("AB"), SaveCompletion::Drained);
        assert!(!state.is_in_flight());
    }

    #[test]
    fn single_flight_escape_revert_queues_pre_edit_server_value_when_in_flight() {
        let mut state = SingleFlightSaveState::new();
        assert_eq!(state.revert("Original"), SaveDispatch::NoOp);

        assert_eq!(
            state.submit(String::from("AB"), "Original"),
            SaveDispatch::Start(String::from("AB"))
        );
        assert_eq!(state.revert("Original"), SaveDispatch::Queued);
        assert_eq!(
            state.on_success("AB"),
            SaveCompletion::StartNext(String::from("Original"))
        );
        assert_eq!(state.on_success("Original"), SaveCompletion::Drained);
        assert!(!state.is_in_flight());
    }

    #[test]
    fn single_flight_failure_and_cancel_reset_cleanly() {
        let mut state = SingleFlightSaveState::new();
        assert_eq!(
            state.submit(String::from("Draft"), "Original"),
            SaveDispatch::Start(String::from("Draft"))
        );
        assert_eq!(
            state.submit(String::from("Draft 2"), "Original"),
            SaveDispatch::Queued
        );
        state.on_failure();
        assert!(!state.is_in_flight());
        assert_eq!(
            state.submit(String::from("Draft 2"), "Original"),
            SaveDispatch::Start(String::from("Draft 2"))
        );

        assert_eq!(
            state.submit(String::from("Draft 3"), "Original"),
            SaveDispatch::Queued
        );
        state.cancel();
        assert_eq!(state.on_success("Draft 2"), SaveCompletion::Drained);
    }
}
