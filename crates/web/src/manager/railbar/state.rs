// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use leptos::html::Button;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::{EventTarget, HtmlElement, KeyboardEvent};

use crate::chat_role::ChatScope;
use crate::client_state::ManagerRailMode;
use crate::dom_events::{has_open_modal_dialog, is_editable_target};
use crate::manager::composer::ComposerPopover;
use crate::manager::railbar::RailbarCtx;
use crate::manager::railbar::delete_flow::{PendingDelete, RailbarDeleteController};
use crate::manager::railbar::rename_flow::{RailbarRenameController, RenameSurface};
use crate::manager::railbar::tree::{
    FilterMode, LocalCalendarBounds, UnreadTracker, current_local_calendar_bounds,
};
use crate::timer::BrowserTimer;

const DESKTOP_DOCK_MEDIA_QUERY: &str = "(min-width: 48rem)";
const WIDE_DESKTOP_MEDIA_QUERY: &str = "(min-width: 64rem)";
const CLOCK_REFRESH_INTERVAL_MS: i32 = 60_000;
const COMPOSER_INPUT_SELECTOR: &str = "[data-manager-composer-input='true']";

pub(crate) fn focus_composer_input() {
    let Some(doc) = web_sys::window().and_then(|win| win.document()) else {
        return;
    };
    if let Ok(Some(el)) = doc.query_selector(COMPOSER_INPUT_SELECTOR)
        && let Ok(html_el) = el.dyn_into::<HtmlElement>()
        && let Err(err) = html_el.focus()
    {
        web_sys::console::warn_2(&"composer focus failed".into(), &err);
    }
}

fn media_matches(query: &str) -> Option<bool> {
    web_sys::window()
        .and_then(|win| win.match_media(query).ok().flatten())
        .map(|list| list.matches())
}

fn initial_rail_collapsed() -> bool {
    if let Some(saved) = ManagerRailMode::load() {
        return saved == ManagerRailMode::Collapsed;
    }
    media_matches(WIDE_DESKTOP_MEDIA_QUERY) == Some(false)
}

fn update_unread_and_republish(
    unread_tracker: StoredValue<UnreadTracker>,
    unread_ids: RwSignal<HashSet<i64>>,
    mutate: impl FnOnce(&mut UnreadTracker) -> bool,
) {
    if unread_tracker.try_update_value(mutate) == Some(true) {
        let next = unread_tracker.with_value(|tracker| tracker.unread_ids().clone());
        unread_ids.set(next);
    }
}

struct ClockTimerSlot {
    timer: Option<BrowserTimer>,
}

struct ShortcutKeydownGuard {
    target: EventTarget,
    callback: Closure<dyn FnMut(KeyboardEvent)>,
}

impl Drop for ShortcutKeydownGuard {
    fn drop(&mut self) {
        if let Err(err) = self
            .target
            .remove_event_listener_with_callback("keydown", self.callback.as_ref().unchecked_ref())
        {
            web_sys::console::warn_2(&"railbar keydown listener removal failed".into(), &err);
        }
    }
}

pub(super) fn hidden_ids_for_scope(
    scope: Option<&ChatScope>,
    pending: Option<&PendingDelete>,
    deleting_ids: &HashSet<i64>,
) -> HashSet<i64> {
    let mut hidden = deleting_ids.clone();
    if let (Some(active_scope), Some(item)) = (scope, pending)
        && item.scope == *active_scope
    {
        hidden.extend([item.conversation_id]);
    }
    hidden
}

#[derive(Clone, Copy)]
pub(in crate::manager) struct RailbarState {
    pub(in crate::manager) collapsed: RwSignal<bool>,
    pub(super) mobile_drawer_open: RwSignal<bool>,
    pub(super) restore_mobile_trigger_focus: RwSignal<bool>,
    pub(super) mobile_edit_mode: RwSignal<bool>,
    pub(super) filter_mode: RwSignal<FilterMode>,
    pub(super) search_open: RwSignal<bool>,
    pub(super) search_query: RwSignal<String>,
    pub(super) unread_ids: RwSignal<HashSet<i64>>,
    pub(super) unread_tracker: StoredValue<UnreadTracker>,
    pub(super) calendar_bounds: RwSignal<Option<LocalCalendarBounds>>,
    pub(super) delete_flow: RailbarDeleteController,
    pub(super) rename_flow: RailbarRenameController,
    pub(super) mobile_trigger_ref: NodeRef<Button>,
}

impl RailbarState {
    pub(in crate::manager) fn new(ctx: RailbarCtx) -> Self {
        let collapsed = RwSignal::new(initial_rail_collapsed());
        let mobile_drawer_open = RwSignal::new(false);
        let restore_mobile_trigger_focus = RwSignal::new(true);
        let mobile_edit_mode = RwSignal::new(false);
        let filter_mode = RwSignal::new(FilterMode::All);
        let search_open = RwSignal::new(false);
        let search_query = RwSignal::new(String::new());
        let unread_ids = RwSignal::new(HashSet::<i64>::new());
        let unread_tracker = StoredValue::new(UnreadTracker::default());
        let calendar_bounds = RwSignal::new(current_local_calendar_bounds());
        let mobile_trigger_ref = NodeRef::<Button>::new();

        let actions = ctx.actions();
        let on_select_mark_read = Callback::new(move |cid: i64| {
            update_unread_and_republish(unread_tracker, unread_ids, |tracker| {
                tracker.mark_read(cid)
            });
            actions.on_select.run(cid);
        });

        let delete_flow = RailbarDeleteController::new(
            actions.on_commit_delete,
            actions.on_keepalive_delete,
            on_select_mark_read,
            actions.on_new_chat,
        );
        let rename_flow = RailbarRenameController::new();

        let state = Self {
            collapsed,
            mobile_drawer_open,
            restore_mobile_trigger_focus,
            mobile_edit_mode,
            filter_mode,
            search_open,
            search_query,
            unread_ids,
            unread_tracker,
            calendar_bounds,
            delete_flow,
            rename_flow,
            mobile_trigger_ref,
        };

        state.wire_effects(ctx);
        state
    }

    pub(super) fn set_collapsed(self, next: bool) {
        self.collapsed.set(next);
        let mode = if next {
            ManagerRailMode::Collapsed
        } else {
            ManagerRailMode::Expanded
        };
        mode.save();
    }

    pub(super) fn close_mobile_drawer(self, restore_trigger: bool) {
        self.rename_flow.cancel_surface(RenameSurface::RailbarRow);
        self.restore_mobile_trigger_focus.set(restore_trigger);
        self.mobile_drawer_open.set(false);
    }

    pub(super) fn mark_read_and_republish(self, cid: i64) {
        update_unread_and_republish(self.unread_tracker, self.unread_ids, |tracker| {
            tracker.mark_read(cid)
        });
    }

    pub(super) fn forget_unread_and_republish(self, cid: i64) {
        update_unread_and_republish(self.unread_tracker, self.unread_ids, |tracker| {
            tracker.forget(cid)
        });
    }

    fn wire_effects(self, ctx: RailbarCtx) {
        let project_reset = Effect::new(move |prev_scope: Option<Option<ChatScope>>| {
            let scope = ctx.scope.get();
            if let Some(prev) = prev_scope
                && prev != scope
            {
                self.delete_flow.commit_pending();
                self.delete_flow.clear_confirm_without_focus();
                self.rename_flow.clear();
                self.close_mobile_drawer(false);
                self.mobile_edit_mode.set(false);
                self.search_open.set(false);
                self.search_query.set(String::new());
                self.filter_mode.set(FilterMode::All);
                self.unread_tracker
                    .update_value(|tracker| tracker.reset_for_scope(scope.as_ref()));
                self.unread_ids.set(HashSet::new());
            }
            scope
        });

        let sync_unread = Effect::new(move |_| {
            let scope = ctx.scope.get();
            let active_id = ctx
                .active_conversation
                .with(|conv| conv.as_ref().map(|item| item.id));
            let hidden = hidden_ids_for_scope(
                scope.as_ref(),
                self.delete_flow.pending_delete.get().as_ref(),
                &ctx.deleting_conversation_ids.get(),
            );
            ctx.conversations.with(|convs| {
                update_unread_and_republish(self.unread_tracker, self.unread_ids, |tracker| {
                    tracker.observe_snapshot(scope.as_ref(), convs, active_id, &hidden)
                });
            });
            self.calendar_bounds.set(current_local_calendar_bounds());
        });

        let prune_confirm = Effect::new(move |_| {
            let Some(cid) = self.delete_flow.confirming_id.get_untracked() else {
                return;
            };
            let still_exists = ctx
                .conversations
                .with(|list| list.iter().any(|conv| conv.id == cid));
            if !still_exists {
                self.delete_flow.clear_confirm_without_focus();
            }
        });

        let prune_rename = Effect::new(move |_| {
            let active_id = ctx
                .active_conversation
                .with(|conv| conv.as_ref().map(|item| item.id));
            if let Some(editing_id) = self.rename_flow.active_conversation_id() {
                let still_exists = ctx
                    .conversations
                    .with(|list| list.iter().any(|conv| conv.id == editing_id));
                if !still_exists {
                    self.rename_flow.clear();
                } else if active_id != Some(editing_id) {
                    self.rename_flow.cancel_surface(RenameSurface::StageHeader);
                }
            }
        });

        let clock_slot = self.start_clock_timer();
        let keydown_guard = StoredValue::new_local(attach_railbar_shortcuts(self, ctx));

        on_cleanup(move || {
            project_reset.stop();
            sync_unread.stop();
            prune_confirm.stop();
            prune_rename.stop();
            clock_slot.update_value(|holder| {
                if let Some(timer) = holder.borrow_mut().timer.as_mut() {
                    timer.cancel();
                }
            });
            keydown_guard.update_value(|guard| drop(guard.take()));
        });
    }

    fn start_clock_timer(self) -> StoredValue<Rc<RefCell<ClockTimerSlot>>, LocalStorage> {
        let clock_slot =
            StoredValue::new_local(Rc::new(RefCell::new(ClockTimerSlot { timer: None })));
        if let Some(window) = web_sys::window() {
            clock_slot.with_value(|holder| {
                let weak = Rc::downgrade(holder);
                let timer = BrowserTimer::new(
                    &window,
                    &weak,
                    |slot| slot.timer.as_mut(),
                    move |owner| {
                        if !self.calendar_bounds.is_disposed() {
                            self.calendar_bounds.set(current_local_calendar_bounds());
                        }
                        if let Some(t) = owner.borrow_mut().timer.as_mut()
                            && let Err(err) = t.arm(CLOCK_REFRESH_INTERVAL_MS)
                        {
                            web_sys::console::warn_2(&"clock refresh re-arm failed".into(), &err);
                        }
                    },
                );
                holder.borrow_mut().timer = Some(timer);
                if let Some(t) = holder.borrow_mut().timer.as_mut()
                    && let Err(err) = t.arm(CLOCK_REFRESH_INTERVAL_MS)
                {
                    web_sys::console::warn_2(&"clock refresh arm failed".into(), &err);
                }
            });
        }
        clock_slot
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RailbarShortcut {
    OpenSearch,
}

pub(super) fn classify_railbar_shortcut(key: &str) -> Option<RailbarShortcut> {
    (key == "/").then_some(RailbarShortcut::OpenSearch)
}

fn attach_railbar_shortcuts(state: RailbarState, ctx: RailbarCtx) -> Option<ShortcutKeydownGuard> {
    let window = web_sys::window()?;
    let target: EventTarget = window.into();
    let callback = Closure::<dyn FnMut(KeyboardEvent)>::new(move |event: KeyboardEvent| {
        if event.default_prevented() {
            return;
        }
        let overlays = ctx.overlays();
        let has_higher_surface = ctx
            .schedules()
            .is_some_and(|schedules| schedules.open.get_untracked())
            || ctx
                .session_controls()
                .is_some_and(|ctrl| ctrl.worktree_menu_open.get_untracked())
            || overlays.stop_vm_confirm_open.get_untracked()
            || overlays.composer_popover.get_untracked() != ComposerPopover::None
            || overlays.activity_tray_open.get_untracked()
            || has_open_modal_dialog();
        let key = event.key();
        if key == "Escape" {
            if has_higher_surface {
                return;
            }
            if state.rename_flow.cancel_and_restore_focus() || state.delete_flow.cancel_confirm() {
                event.prevent_default();
            } else if state.search_open.get_untracked() {
                state.search_query.set(String::new());
                state.search_open.set(false);
                event.prevent_default();
            } else if state.mobile_drawer_open.get_untracked() {
                state.close_mobile_drawer(true);
                event.prevent_default();
            }
            return;
        }
        if event.ctrl_key() || event.meta_key() || event.alt_key() {
            return;
        }
        if is_editable_target(event.target()) || has_higher_surface {
            return;
        }
        if matches!(
            classify_railbar_shortcut(&key),
            Some(RailbarShortcut::OpenSearch)
        ) {
            if media_matches(DESKTOP_DOCK_MEDIA_QUERY) != Some(true) {
                return;
            }
            event.prevent_default();
            if state.collapsed.get_untracked() {
                state.set_collapsed(false);
            }
            state.search_open.set(true);
        }
    });
    match target.add_event_listener_with_callback("keydown", callback.as_ref().unchecked_ref()) {
        Ok(()) => Some(ShortcutKeydownGuard { target, callback }),
        Err(err) => {
            web_sys::console::warn_2(&"railbar keydown listener attach failed".into(), &err);
            None
        }
    }
}

#[cfg(test)]
mod shortcut_tests {
    use super::{RailbarShortcut, classify_railbar_shortcut};

    #[test]
    fn railbar_shortcut_opens_search_on_slash_and_ignores_new_chat_n_key() {
        assert_eq!(
            classify_railbar_shortcut("/"),
            Some(RailbarShortcut::OpenSearch)
        );
        assert_eq!(classify_railbar_shortcut("n"), None);
        assert_eq!(classify_railbar_shortcut("N"), None);
    }
}
