// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{TitleRejection, normalize_manual_conversation_title};
use leptos::prelude::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RenameSurface {
    StageHeader,
    RailbarRow,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ActiveRename {
    pub(super) surface: RenameSurface,
    pub(super) conversation_id: i64,
    pub(super) original_title: String,
    pub(super) draft: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RenameCommit {
    Unchanged,
    Submit { conversation_id: i64, title: String },
    Invalid(TitleRejection),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct RenameFlowState {
    pub(super) active: Option<ActiveRename>,
}

impl RenameFlowState {
    pub(super) fn start(&mut self, surface: RenameSurface, conversation_id: i64, current: String) {
        self.active = Some(ActiveRename {
            surface,
            conversation_id,
            draft: current.clone(),
            original_title: current,
        });
    }

    pub(super) fn set_draft(&mut self, next: String) {
        if let Some(active) = self.active.as_mut() {
            active.draft = next;
        }
    }

    pub(super) fn cancel(&mut self) -> Option<(RenameSurface, i64)> {
        self.active
            .take()
            .map(|item| (item.surface, item.conversation_id))
    }

    pub(super) fn cancel_surface(&mut self, surface: RenameSurface) {
        if self
            .active
            .as_ref()
            .is_some_and(|item| item.surface == surface)
        {
            self.active = None;
        }
    }

    pub(super) fn commit(&mut self) -> Option<(RenameCommit, Option<(RenameSurface, i64)>)> {
        let active = self.active.as_ref()?;
        let normalized = match normalize_manual_conversation_title(&active.draft) {
            Ok(title) => title,
            Err(rejection) => return Some((RenameCommit::Invalid(rejection), None)),
        };
        let original_normalized = normalize_manual_conversation_title(&active.original_title).ok();
        let target = (active.surface, active.conversation_id);
        self.active = None;
        let outcome = if original_normalized.as_deref() == Some(normalized.as_str()) {
            RenameCommit::Unchanged
        } else {
            RenameCommit::Submit {
                conversation_id: target.1,
                title: normalized,
            }
        };
        Some((outcome, Some(target)))
    }

    pub(super) fn commit_on_blur(&mut self) -> Option<RenameCommit> {
        let active = self.active.as_ref()?;
        if let Ok(title) = normalize_manual_conversation_title(&active.draft) {
            let original_normalized =
                normalize_manual_conversation_title(&active.original_title).ok();
            let conversation_id = active.conversation_id;
            self.active = None;
            if original_normalized.as_deref() == Some(title.as_str()) {
                Some(RenameCommit::Unchanged)
            } else {
                Some(RenameCommit::Submit {
                    conversation_id,
                    title,
                })
            }
        } else {
            self.active = None;
            Some(RenameCommit::Unchanged)
        }
    }
}

#[must_use]
pub(super) fn format_title_rejection(rejection: TitleRejection) -> String {
    match rejection {
        TitleRejection::Blank => String::from("Chat title cannot be empty."),
        TitleRejection::TooLong { max_chars, .. } => {
            format!("Chat title cannot exceed {max_chars} characters.")
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct RailbarRenameController {
    active: RwSignal<Option<ActiveRename>>,
    restore_focus: RwSignal<Option<(RenameSurface, i64)>>,
}

impl RailbarRenameController {
    #[must_use]
    pub(super) fn new() -> Self {
        Self {
            active: RwSignal::new(None),
            restore_focus: RwSignal::new(None),
        }
    }

    #[must_use]
    pub(super) fn is_editing(self, surface: RenameSurface, conversation_id: i64) -> bool {
        self.active.with(|current| {
            current.as_ref().is_some_and(|item| {
                item.surface == surface && item.conversation_id == conversation_id
            })
        })
    }

    #[must_use]
    pub(super) fn active_conversation_id(self) -> Option<i64> {
        self.active
            .with(|current| current.as_ref().map(|item| item.conversation_id))
    }

    #[must_use]
    pub(super) fn draft_value(self) -> String {
        self.active.with(|current| {
            current
                .as_ref()
                .map_or_else(String::new, |item| item.draft.clone())
        })
    }

    #[must_use]
    pub(super) fn restore_focus_target(self) -> Option<(RenameSurface, i64)> {
        self.restore_focus.get()
    }

    pub(super) fn clear_restore_focus(self, surface: RenameSurface, conversation_id: i64) {
        if self.restore_focus.is_disposed() {
            return;
        }
        self.restore_focus.update(|slot| {
            if *slot == Some((surface, conversation_id)) {
                *slot = None;
            }
        });
    }

    pub(super) fn start(self, surface: RenameSurface, conversation_id: i64, current_title: String) {
        if self.active.is_disposed() {
            return;
        }
        if !self.restore_focus.is_disposed() {
            self.restore_focus.set(None);
        }
        self.active.update(|slot| {
            let mut state = RenameFlowState {
                active: slot.take(),
            };
            state.start(surface, conversation_id, current_title);
            *slot = state.active;
        });
    }

    pub(super) fn set_draft(self, next: String) {
        if self.active.is_disposed() {
            return;
        }
        self.active.update(|slot| {
            let mut state = RenameFlowState {
                active: slot.take(),
            };
            state.set_draft(next);
            *slot = state.active;
        });
    }

    pub(super) fn clear(self) {
        if self.active.is_disposed() {
            return;
        }
        if !self.restore_focus.is_disposed() {
            self.restore_focus.set(None);
        }
        self.active.update(|slot| {
            *slot = None;
        });
    }

    pub(super) fn cancel_and_restore_focus(self) -> bool {
        if self.active.is_disposed() {
            return false;
        }
        let mut target = None;
        self.active.update(|slot| {
            let mut state = RenameFlowState {
                active: slot.take(),
            };
            target = state.cancel();
            *slot = state.active;
        });
        if let Some(focus_target) = target {
            if !self.restore_focus.is_disposed() {
                self.restore_focus.set(Some(focus_target));
            }
            true
        } else {
            false
        }
    }

    pub(super) fn cancel_surface(self, surface: RenameSurface) {
        if self.active.is_disposed() {
            return;
        }
        self.active.update(|slot| {
            let mut state = RenameFlowState {
                active: slot.take(),
            };
            state.cancel_surface(surface);
            *slot = state.active;
        });
    }

    pub(super) fn commit_and_restore_focus(self) -> Option<RenameCommit> {
        if self.active.is_disposed() {
            return None;
        }
        let mut outcome = None;
        let mut restore_target = None;
        self.active.update(|slot| {
            let mut state = RenameFlowState {
                active: slot.take(),
            };
            if let Some((commit_outcome, target)) = state.commit() {
                outcome = Some(commit_outcome);
                restore_target = target;
            }
            *slot = state.active;
        });
        if let Some(target) = restore_target
            && !self.restore_focus.is_disposed()
        {
            self.restore_focus.set(Some(target));
        }
        outcome
    }

    pub(super) fn commit_on_blur(self) -> Option<RenameCommit> {
        if self.active.is_disposed() {
            return None;
        }
        let mut outcome = None;
        self.active.update(|slot| {
            let mut state = RenameFlowState {
                active: slot.take(),
            };
            outcome = state.commit_on_blur();
            *slot = state.active;
        });
        outcome
    }
}
