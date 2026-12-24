// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use beamshift_contracts::ManagerConversationDto;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::{Event, EventTarget};

use crate::chat_role::ChatScope;
use crate::manager::railbar::tree::{
    FilterMode, LocalCalendarBounds, build_grouped_tree, conversation_title, flatten_tree_ids,
    pick_next_active_after_delete,
};
use crate::timer::BrowserTimer;

pub(super) const UNDO_WINDOW_MS: i32 = 6_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PendingDelete {
    pub(super) scope: ChatScope,
    pub(super) conversation_id: i64,
    pub(super) title: String,
    pub(super) was_active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ConfirmDeletePlan {
    pub(super) pending: PendingDelete,
    pub(super) next_active_id: Option<i64>,
    pub(super) announcement: String,
}

pub(super) struct ConfirmDeleteInput<'a> {
    pub(super) scope: &'a ChatScope,
    pub(super) conversations: &'a [ManagerConversationDto],
    pub(super) hidden_ids: &'a HashSet<i64>,
    pub(super) unread_ids: &'a HashSet<i64>,
    pub(super) bounds: Option<LocalCalendarBounds>,
    pub(super) active_conversation_id: Option<i64>,
    pub(super) target_id: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct DeleteFlowState {
    pub(super) confirming_id: Option<i64>,
    pub(super) restore_delete_focus_id: Option<i64>,
    pub(super) pending_delete: Option<PendingDelete>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum DeleteNavigation {
    #[default]
    Stay,
    Select(i64),
    OpenNewChat,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum UndoTimerAction {
    #[default]
    Cancel,
    Restart,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct DeleteFlowEffects {
    pub(super) commit: Option<(ChatScope, i64)>,
    pub(super) navigation: DeleteNavigation,
    pub(super) timer: UndoTimerAction,
    pub(super) announcement: Option<String>,
    pub(super) bump_undo_focus: bool,
}

impl DeleteFlowState {
    pub(super) fn request_confirm(&mut self, conv_id: i64) {
        self.restore_delete_focus_id = None;
        self.confirming_id = Some(conv_id);
    }

    pub(super) fn cancel_confirm(&mut self) -> bool {
        let Some(cancelled_id) = self.confirming_id.take() else {
            return false;
        };
        self.restore_delete_focus_id = Some(cancelled_id);
        true
    }

    pub(super) fn clear_confirm_without_focus(&mut self) {
        self.confirming_id = None;
    }

    pub(super) fn start_pending_delete(
        &mut self,
        input: &ConfirmDeleteInput<'_>,
    ) -> DeleteFlowEffects {
        let mut effects = self.commit_pending();
        let mut effective_hidden = input.hidden_ids.clone();
        if let Some((ref committed_scope, committed_cid)) = effects.commit
            && committed_scope == input.scope
        {
            effective_hidden.extend([committed_cid]);
        }
        let Some(plan) = plan_confirm_delete(
            input.scope,
            input.conversations,
            &effective_hidden,
            input.unread_ids,
            input.bounds,
            input.active_conversation_id,
            input.target_id,
        ) else {
            self.confirming_id = None;
            return effects;
        };
        self.confirming_id = None;
        self.restore_delete_focus_id = None;
        let was_active = plan.pending.was_active;
        self.pending_delete = Some(plan.pending);
        if was_active {
            effects.navigation = match plan.next_active_id {
                Some(next_id) => DeleteNavigation::Select(next_id),
                None => DeleteNavigation::OpenNewChat,
            };
        }
        effects.timer = UndoTimerAction::Restart;
        effects.bump_undo_focus = true;
        effects.announcement = Some(plan.announcement);
        effects
    }

    pub(super) fn undo_pending(&mut self) -> DeleteFlowEffects {
        let mut effects = DeleteFlowEffects {
            timer: UndoTimerAction::Cancel,
            ..DeleteFlowEffects::default()
        };
        let Some(restored) = self.pending_delete.take() else {
            return effects;
        };
        if restored.was_active {
            effects.navigation = DeleteNavigation::Select(restored.conversation_id);
        }
        effects.announcement = Some(format!("Restored {}.", restored.title));
        effects
    }

    pub(super) fn commit_pending(&mut self) -> DeleteFlowEffects {
        let mut effects = DeleteFlowEffects {
            timer: UndoTimerAction::Cancel,
            ..DeleteFlowEffects::default()
        };
        if let Some(pending) = self.pending_delete.take() {
            effects.commit = Some((pending.scope, pending.conversation_id));
        }
        effects
    }
}

#[must_use]
pub(super) fn plan_confirm_delete(
    scope: &ChatScope,
    conversations: &[ManagerConversationDto],
    hidden_ids: &HashSet<i64>,
    unread_ids: &HashSet<i64>,
    bounds: Option<LocalCalendarBounds>,
    active_conversation_id: Option<i64>,
    target_id: i64,
) -> Option<ConfirmDeletePlan> {
    let target = conversations.iter().find(|conv| conv.id == target_id)?;
    let title = conversation_title(target).into_owned();
    let was_active = active_conversation_id == Some(target_id);
    let groups = build_grouped_tree(
        conversations,
        hidden_ids,
        unread_ids,
        FilterMode::All,
        "",
        bounds,
    );
    let ordered_ids = flatten_tree_ids(&groups);
    let next_active_id = if was_active {
        pick_next_active_after_delete(&ordered_ids, target_id)
    } else {
        None
    };
    let announcement = if was_active {
        match next_active_id
            .and_then(|next_id| conversations.iter().find(|conv| conv.id == next_id))
        {
            Some(next_conv) => {
                let next_title = conversation_title(next_conv);
                format!("Deleted {title}. Switched to {next_title}.")
            }
            None => format!("Deleted {title}. Switched to New chat."),
        }
    } else {
        format!("Deleted {title}.")
    };
    Some(ConfirmDeletePlan {
        pending: PendingDelete {
            scope: scope.clone(),
            conversation_id: target_id,
            title,
            was_active,
        },
        next_active_id,
        announcement,
    })
}

struct UndoTimerSlot {
    timer: Option<BrowserTimer>,
}

struct DeleteFlowInner {
    state: DeleteFlowState,
    timer_slot: Rc<RefCell<UndoTimerSlot>>,
    on_commit_delete: Callback<(ChatScope, i64)>,
    on_keepalive_delete: Callback<(ChatScope, i64)>,
    on_select: Callback<i64>,
    on_new_chat: Callback<()>,
}

struct PageHideGuard {
    target: EventTarget,
    callback: Closure<dyn FnMut(Event)>,
}

impl Drop for PageHideGuard {
    fn drop(&mut self) {
        if let Err(err) = self
            .target
            .remove_event_listener_with_callback("pagehide", self.callback.as_ref().unchecked_ref())
        {
            web_sys::console::warn_2(&"pagehide listener removal failed".into(), &err);
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct RailbarDeleteController {
    pub(super) confirming_id: RwSignal<Option<i64>>,
    pub(super) restore_delete_focus_id: RwSignal<Option<i64>>,
    pub(super) pending_delete: RwSignal<Option<PendingDelete>>,
    pub(super) live_announcement: RwSignal<String>,
    pub(super) undo_focus_seq: RwSignal<u64>,
    inner: StoredValue<DeleteFlowInner, LocalStorage>,
}

impl RailbarDeleteController {
    pub(super) fn new(
        on_commit_delete: Callback<(ChatScope, i64)>,
        on_keepalive_delete: Callback<(ChatScope, i64)>,
        on_select: Callback<i64>,
        on_new_chat: Callback<()>,
    ) -> Self {
        let confirming_id = RwSignal::new(Option::<i64>::None);
        let restore_delete_focus_id = RwSignal::new(Option::<i64>::None);
        let pending_delete = RwSignal::new(Option::<PendingDelete>::None);
        let live_announcement = RwSignal::new(String::new());
        let undo_focus_seq = RwSignal::new(0_u64);
        let holder = Rc::new(RefCell::new(UndoTimerSlot { timer: None }));
        let inner = StoredValue::new_local(DeleteFlowInner {
            state: DeleteFlowState::default(),
            timer_slot: Rc::clone(&holder),
            on_commit_delete,
            on_keepalive_delete,
            on_select,
            on_new_chat,
        });

        let controller = Self {
            confirming_id,
            restore_delete_focus_id,
            pending_delete,
            live_announcement,
            undo_focus_seq,
            inner,
        };

        if let Some(window) = web_sys::window() {
            let weak = Rc::downgrade(&holder);
            let timer = BrowserTimer::new(
                &window,
                &weak,
                |slot| slot.timer.as_mut(),
                move |_| {
                    controller.commit_pending();
                },
            );
            holder.borrow_mut().timer = Some(timer);

            let pagehide_guard = attach_pagehide_flush(controller);
            let guard_slot = StoredValue::new_local(pagehide_guard);
            on_cleanup(move || {
                controller.commit_pending();
                guard_slot.update_value(|slot| drop(slot.take()));
            });
        } else {
            on_cleanup(move || {
                controller.commit_pending();
            });
        }

        controller
    }

    fn sync_signals(self, snapshot: &DeleteFlowState) {
        if !self.confirming_id.is_disposed()
            && self.confirming_id.get_untracked() != snapshot.confirming_id
        {
            self.confirming_id.set(snapshot.confirming_id);
        }
        if !self.restore_delete_focus_id.is_disposed()
            && self.restore_delete_focus_id.get_untracked() != snapshot.restore_delete_focus_id
        {
            self.restore_delete_focus_id
                .set(snapshot.restore_delete_focus_id);
        }
        if !self.pending_delete.is_disposed()
            && self.pending_delete.get_untracked() != snapshot.pending_delete
        {
            self.pending_delete.set(snapshot.pending_delete.clone());
        }
    }

    fn apply_effects(self, effects: DeleteFlowEffects) {
        self.cancel_timer();
        let Some((on_commit, on_select, on_new_chat)) = self
            .inner
            .try_with_value(|inner| (inner.on_commit_delete, inner.on_select, inner.on_new_chat))
        else {
            return;
        };
        if let Some((pid, cid)) = effects.commit {
            on_commit.run((pid, cid));
        }
        match effects.navigation {
            DeleteNavigation::Stay => {}
            DeleteNavigation::Select(next_id) => on_select.run(next_id),
            DeleteNavigation::OpenNewChat => on_new_chat.run(()),
        }
        if effects.timer == UndoTimerAction::Restart {
            self.arm_timer();
        }
        if effects.bump_undo_focus && !self.undo_focus_seq.is_disposed() {
            self.undo_focus_seq.update(|seq| *seq = seq.wrapping_add(1));
        }
        if let Some(message) = effects.announcement {
            self.announce(message);
        }
    }

    pub(super) fn announce(self, message: String) {
        if self.live_announcement.is_disposed() {
            return;
        }
        self.live_announcement.set(String::new());
        request_animation_frame(move || {
            if !self.live_announcement.is_disposed() {
                self.live_announcement.set(message);
            }
        });
    }

    pub(super) fn request_confirm(self, conv_id: i64) {
        let Some(snapshot) = self.inner.try_update_value(|inner| {
            inner.state.request_confirm(conv_id);
            inner.state.clone()
        }) else {
            return;
        };
        self.sync_signals(&snapshot);
    }

    pub(super) fn cancel_confirm(self) -> bool {
        let Some((cancelled, snapshot)) = self.inner.try_update_value(|inner| {
            let cancelled = inner.state.cancel_confirm();
            (cancelled, inner.state.clone())
        }) else {
            return false;
        };
        self.sync_signals(&snapshot);
        cancelled
    }

    pub(super) fn clear_confirm_without_focus(self) {
        let Some(snapshot) = self.inner.try_update_value(|inner| {
            inner.state.clear_confirm_without_focus();
            inner.state.clone()
        }) else {
            return;
        };
        self.sync_signals(&snapshot);
    }

    pub(super) fn clear_restore_focus(self, conv_id: i64) {
        let Some(snapshot) = self.inner.try_update_value(|inner| {
            if inner.state.restore_delete_focus_id == Some(conv_id) {
                inner.state.restore_delete_focus_id = None;
            }
            inner.state.clone()
        }) else {
            return;
        };
        self.sync_signals(&snapshot);
    }

    pub(super) fn start_pending_delete(self, input: &ConfirmDeleteInput<'_>) {
        let Some((effects, snapshot)) = self.inner.try_update_value(|inner| {
            let effects = inner.state.start_pending_delete(input);
            (effects, inner.state.clone())
        }) else {
            return;
        };
        self.sync_signals(&snapshot);
        self.apply_effects(effects);
    }

    pub(super) fn undo_pending(self) {
        let Some((effects, snapshot)) = self.inner.try_update_value(|inner| {
            let effects = inner.state.undo_pending();
            (effects, inner.state.clone())
        }) else {
            return;
        };
        self.sync_signals(&snapshot);
        self.apply_effects(effects);
    }

    pub(super) fn commit_pending(self) {
        let Some((effects, snapshot)) = self.inner.try_update_value(|inner| {
            let effects = inner.state.commit_pending();
            (effects, inner.state.clone())
        }) else {
            self.cancel_timer();
            return;
        };
        self.sync_signals(&snapshot);
        self.apply_effects(effects);
    }

    fn flush_keepalive(self) {
        let Some((effects, snapshot, on_keepalive)) = self.inner.try_update_value(|inner| {
            let effects = inner.state.commit_pending();
            (effects, inner.state.clone(), inner.on_keepalive_delete)
        }) else {
            self.cancel_timer();
            return;
        };
        self.sync_signals(&snapshot);
        self.cancel_timer();
        if let Some((pid, cid)) = effects.commit {
            on_keepalive.run((pid, cid));
        }
    }

    fn arm_timer(self) {
        if self.inner.is_disposed() {
            return;
        }
        self.inner.with_value(|inner| {
            if let Some(timer) = inner.timer_slot.borrow_mut().timer.as_mut()
                && let Err(err) = timer.arm(UNDO_WINDOW_MS)
            {
                web_sys::console::warn_2(&"undo delete timer failed".into(), &err);
            }
        });
    }

    fn cancel_timer(self) {
        if self.inner.is_disposed() {
            return;
        }
        self.inner.with_value(|inner| {
            if let Some(timer) = inner.timer_slot.borrow_mut().timer.as_mut() {
                timer.cancel();
            }
        });
    }
}

fn attach_pagehide_flush(controller: RailbarDeleteController) -> Option<PageHideGuard> {
    let window = web_sys::window()?;
    let target: EventTarget = window.into();
    let callback = Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
        controller.flush_keepalive();
    });
    match target.add_event_listener_with_callback("pagehide", callback.as_ref().unchecked_ref()) {
        Ok(()) => Some(PageHideGuard { target, callback }),
        Err(err) => {
            web_sys::console::warn_2(&"pagehide listener attach failed".into(), &err);
            None
        }
    }
}
