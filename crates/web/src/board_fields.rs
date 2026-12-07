// SPDX-License-Identifier: AGPL-3.0-only

use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::api::ClientApiError;
use crate::icons::IconCheck;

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

pub fn run_save<T>(
    state: RwSignal<SaveState>,
    request: impl Future<Output = Result<T, ClientApiError>> + 'static,
) {
    state.set(SaveState::Saving);
    spawn_local(async move {
        let outcome = match request.await {
            Ok(_record_arrives_with_next_snapshot) => SaveState::Saved,
            Err(err) => SaveState::Failed(SaveFailure::Request(err)),
        };
        if !state.is_disposed() {
            state.set(outcome);
        }
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextRule {
    RequiredTitle,
    FreeText,
}

impl TextRule {
    pub fn normalize(self, text: &str) -> Option<String> {
        match self {
            Self::RequiredTitle => {
                let trimmed = text.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            }
            Self::FreeText => Some(text.to_owned()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TextEdit {
    Synced,
    Typing(String),
    Sent { text: String, server_before: String },
    Rejected(String),
}

#[derive(Clone, Copy)]
pub struct SyncedText {
    server: Signal<String>,
    edit: RwSignal<TextEdit>,
    rule: TextRule,
    save_state: RwSignal<SaveState>,
}

impl SyncedText {
    pub fn new(server: Signal<String>, rule: TextRule, save_state: RwSignal<SaveState>) -> Self {
        Self {
            server,
            edit: RwSignal::new(TextEdit::Synced),
            rule,
            save_state,
        }
    }

    pub fn shown(self) -> String {
        self.edit.with(|edit| match edit {
            TextEdit::Synced => self.server.get(),
            TextEdit::Typing(text) | TextEdit::Rejected(text) => text.clone(),
            TextEdit::Sent {
                text,
                server_before,
            } => {
                let server = self.server.get();
                if server == *server_before {
                    text.clone()
                } else {
                    server
                }
            }
        })
    }

    pub fn is_rejected(self) -> bool {
        self.edit.with(|edit| matches!(edit, TextEdit::Rejected(_)))
    }

    pub fn focus(self) {
        let current = self.shown();
        self.edit.set(TextEdit::Typing(current));
    }

    pub fn input(self, text: String) {
        self.edit.set(TextEdit::Typing(text));
    }

    pub fn revert(self) {
        self.edit.set(TextEdit::Synced);
        if matches!(
            self.save_state.get_untracked(),
            SaveState::Failed(SaveFailure::EmptyTitle)
        ) {
            self.save_state.set(SaveState::Idle);
        }
    }

    pub fn take_commit(self) -> Option<String> {
        let TextEdit::Typing(text) = self.edit.get_untracked() else {
            return None;
        };
        let server_before = self.server.get_untracked();
        match self.rule.normalize(&text) {
            None => {
                self.edit.set(TextEdit::Rejected(text));
                self.save_state
                    .set(SaveState::Failed(SaveFailure::EmptyTitle));
                None
            }
            Some(normalized) if normalized == server_before => {
                self.edit.set(TextEdit::Synced);
                if matches!(self.save_state.get_untracked(), SaveState::Failed(_)) {
                    self.save_state.set(SaveState::Idle);
                }
                None
            }
            Some(normalized) => {
                self.edit.set(TextEdit::Sent {
                    text: normalized.clone(),
                    server_before,
                });
                Some(normalized)
            }
        }
    }
}

#[component]
pub fn SaveIndicator(state: RwSignal<SaveState>) -> impl IntoView {
    view! {
        <span class="inline-flex items-center gap-[5px] text-[12px] text-text-muted whitespace-nowrap min-h-5" aria-live="polite">
            {move || match state.get() {
                SaveState::Idle | SaveState::Failed(_) => ().into_any(),
                SaveState::Saving => view! {
                    <span class="w-[11px] h-[11px] rounded-full border-[1.5px] border-border-strong border-t-text motion-safe:animate-spin" aria-hidden="true"></span>
                    <span>"Saving…"</span>
                }
                .into_any(),
                SaveState::Saved => view! {
                    <IconCheck class="!w-3 !h-3 text-done [stroke-width:2]" />
                    <span>"Saved"</span>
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
