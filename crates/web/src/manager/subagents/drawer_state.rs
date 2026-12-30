// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_contracts::{
    ManagerBlockDto, ManagerRunStatusDto, ManagerStreamingTailDto, ManagerSubagentDetailResponse,
    ManagerSubagentDto, ManagerSubagentStatus, RecoverManagerTurnMode,
};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::api;
use crate::chat_role::ChatSurfaceRole;
use crate::manager::spine::{BranchIntoDraftRequest, SpineCallbacks, SpineUiState};
use crate::url_state::UrlState;

use super::find_subagent_by_id;

#[derive(Clone, Copy)]
pub struct SubagentDrawerCtx {
    pub role: ChatSurfaceRole,
    pub url_state: ReadSignal<UrlState>,
    pub set_url_state: WriteSignal<UrlState>,
    pub inspected_id: RwSignal<Option<i64>>,
    pub detail: RwSignal<Option<ManagerSubagentDetailResponse>>,
    pub project_id: Memo<String>,
    pub project_root: Memo<String>,
    pub worktree_id: Memo<Option<String>>,
    pub conversation_id: Memo<Option<i64>>,
    pub subagents: Memo<Vec<ManagerSubagentDto>>,
    pub ledger_rev: ReadSignal<u64>,
    pub local_refresh: ReadSignal<u64>,
    pub stopping_ids: RwSignal<HashSet<i64>>,
    pub on_stop: Callback<i64>,
    pub on_open_task: Callback<i64>,
    pub show_toast: Callback<(String, bool)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DrawerLoaderStatus {
    Idle,
    InFlight { dirty: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DrawerLoaderState {
    pub(super) generation: u64,
    pub(super) status: DrawerLoaderStatus,
}

impl DrawerLoaderState {
    pub(super) const fn new() -> Self {
        Self {
            generation: 0,
            status: DrawerLoaderStatus::Idle,
        }
    }

    pub(super) fn reset(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.status = DrawerLoaderStatus::Idle;
    }

    pub(super) fn begin_or_mark_dirty(&mut self, context_changed: bool) -> Option<u64> {
        if !context_changed && matches!(self.status, DrawerLoaderStatus::InFlight { .. }) {
            self.status = DrawerLoaderStatus::InFlight { dirty: true };
            return None;
        }
        if context_changed {
            self.generation = self.generation.wrapping_add(1);
        }
        self.status = DrawerLoaderStatus::InFlight { dirty: false };
        Some(self.generation)
    }

    pub(super) fn take_dirty_or_idle(&mut self, generation: u64) -> bool {
        if self.generation != generation {
            return false;
        }
        match self.status {
            DrawerLoaderStatus::InFlight { dirty: true } => {
                self.status = DrawerLoaderStatus::InFlight { dirty: false };
                true
            }
            DrawerLoaderStatus::InFlight { dirty: false } | DrawerLoaderStatus::Idle => {
                self.status = DrawerLoaderStatus::Idle;
                false
            }
        }
    }

    pub(super) fn mark_idle_if_generation(&mut self, generation: u64) {
        if self.generation == generation {
            self.status = DrawerLoaderStatus::Idle;
        }
    }
}

struct DrawerFetchGuard {
    state: StoredValue<DrawerLoaderState>,
    generation: u64,
}

impl Drop for DrawerFetchGuard {
    fn drop(&mut self) {
        if self
            .state
            .try_update_value(|slot| slot.mark_idle_if_generation(self.generation))
            .is_none()
        {
            web_sys::console::debug_1(&"subagent drawer loader state disposed".into());
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct DetailSignals {
    pub(super) detail: RwSignal<Option<ManagerSubagentDetailResponse>>,
    pub(super) set_loading: WriteSignal<bool>,
    pub(super) set_error: WriteSignal<Option<String>>,
    pub(super) loader_state: StoredValue<DrawerLoaderState>,
    pub(super) spine_ui: SpineUiState,
}

pub(super) fn should_refetch_open_subagent(
    current_detail: Option<&ManagerSubagentDetailResponse>,
    live_summary: Option<&ManagerSubagentDto>,
) -> bool {
    let Some(detail) = current_detail else {
        return true;
    };
    if detail.subagent.status == ManagerSubagentStatus::Running {
        return true;
    }
    live_summary.is_some_and(|summary| {
        summary.status == ManagerSubagentStatus::Running
            || summary.updated_at > detail.subagent.updated_at
            || summary.status != detail.subagent.status
    })
}

fn spawn_detail_fetch_loop(
    ctx: SubagentDrawerCtx,
    signals: DetailSignals,
    pid: String,
    conv_id: i64,
    subagent_id: i64,
    generation: u64,
) {
    spawn_local(async move {
        let guard = DrawerFetchGuard {
            state: signals.loader_state,
            generation,
        };
        loop {
            let outcome =
                api::fetch_subagent_detail(ctx.role, Some(&pid), conv_id, subagent_id).await;
            let same_generation = signals
                .loader_state
                .try_get_value()
                .is_some_and(|slot| slot.generation == generation);
            let same_context = ctx.project_id.try_get_untracked().as_deref() == Some(pid.as_str())
                && ctx.conversation_id.try_get_untracked().flatten() == Some(conv_id)
                && ctx.inspected_id.try_get_untracked().flatten() == Some(subagent_id);
            if !same_generation || !same_context {
                break;
            }
            if !signals.set_loading.is_disposed() {
                signals.set_loading.set(false);
            }
            match outcome {
                Ok(loaded) => {
                    if !signals.set_error.is_disposed() {
                        signals.set_error.set(None);
                    }
                    if !signals.detail.is_disposed() {
                        signals.detail.set(Some(loaded));
                    }
                }
                Err(err) => {
                    if !signals.set_error.is_disposed() {
                        signals.set_error.set(Some(err.to_string()));
                    }
                }
            }
            let should_continue = signals
                .loader_state
                .try_update_value(|slot| slot.take_dirty_or_idle(generation))
                .unwrap_or(false);
            if !should_continue {
                break;
            }
        }
        drop(guard);
    });
}

pub(super) fn setup_drawer_effects(ctx: SubagentDrawerCtx, signals: DetailSignals) {
    let close_on_context_change = Effect::new(move |prev: Option<(String, Option<i64>)>| {
        let current = (ctx.project_id.get(), ctx.conversation_id.get());
        if let Some((prev_pid, prev_cid)) = prev {
            let project_switched = !prev_pid.is_empty() && prev_pid != current.0;
            let conv_switched = prev_cid.is_some() && prev_cid != current.1;
            if (project_switched || conv_switched) && ctx.inspected_id.get_untracked().is_some() {
                ctx.inspected_id.set(None);
            }
        }
        current
    });

    let inspected_is_terminal = Memo::new(move |_| {
        let Some(sid) = ctx.inspected_id.get() else {
            return false;
        };
        ctx.subagents.with(|list| {
            find_subagent_by_id(list, sid)
                .is_some_and(|sub| sub.status != ManagerSubagentStatus::Running)
        })
    });

    let load_detail = Effect::new(
        move |prev_context: Option<Option<(String, i64, i64)>>| -> Option<(String, i64, i64)> {
            let pid = ctx.project_id.get();
            let conv_id = ctx.conversation_id.get();
            let subagent_id = ctx.inspected_id.get();
            ctx.ledger_rev.track();
            ctx.local_refresh.track();
            inspected_is_terminal.track();

            let (Some(cid), Some(sid)) = (conv_id, subagent_id) else {
                if signals
                    .loader_state
                    .try_update_value(DrawerLoaderState::reset)
                    .is_some()
                {
                    signals.detail.set(None);
                    signals.set_error.set(None);
                    signals.set_loading.set(false);
                }
                return None;
            };
            if pid.is_empty() {
                return None;
            }

            let live_summary = ctx
                .subagents
                .with_untracked(|list| find_subagent_by_id(list, sid).cloned());
            let current_context = (pid.clone(), cid, sid);
            let context_changed = prev_context.flatten().as_ref() != Some(&current_context);

            if context_changed {
                signals.detail.set(None);
                signals.set_error.set(None);
                signals.set_loading.set(true);
                signals.spine_ui.editing.set(None);
                signals.spine_ui.fork_menu_block.set(None);
            } else {
                let needs_fetch = signals.detail.with_untracked(|cur| {
                    should_refetch_open_subagent(cur.as_ref(), live_summary.as_ref())
                });
                if !needs_fetch {
                    return Some(current_context);
                }
            }

            let Some(generation) = signals
                .loader_state
                .try_update_value(|slot| slot.begin_or_mark_dirty(context_changed))
                .flatten()
            else {
                return Some(current_context);
            };
            spawn_detail_fetch_loop(ctx, signals, pid, cid, sid, generation);
            Some(current_context)
        },
    );

    on_cleanup(move || {
        close_on_context_change.stop();
        load_detail.stop();
    });
}

#[derive(Clone, Copy)]
pub(super) struct DrawerViewState {
    pub(super) summary_subagent: Memo<Option<ManagerSubagentDto>>,
    pub(super) child_subagents: Memo<Vec<ManagerSubagentDto>>,
    pub(super) blocks: Memo<Vec<ManagerBlockDto>>,
    pub(super) streaming_tails: Memo<Vec<ManagerStreamingTailDto>>,
    pub(super) active_working: Memo<bool>,
    pub(super) empty_run_status: Memo<Option<ManagerRunStatusDto>>,
    pub(super) empty_conv_id: Memo<Option<i64>>,
    pub(super) read_only_callbacks: SpineCallbacks,
}

pub(super) fn derive_drawer_view_state(ctx: SubagentDrawerCtx) -> DrawerViewState {
    let summary_subagent = Memo::new(move |_| {
        let sid = ctx.inspected_id.get()?;
        if let Some(loaded) = ctx
            .detail
            .with(|item| item.as_ref().map(|d| d.subagent.clone()))
            && loaded.id == sid
        {
            return Some(loaded);
        }
        ctx.subagents
            .with(|list| find_subagent_by_id(list, sid).cloned())
    });
    let child_subagents = Memo::new(move |_| {
        let Some(sid) = ctx.inspected_id.get() else {
            return Vec::new();
        };
        ctx.subagents.with(|list| {
            list.iter()
                .filter(|item| item.parent_subagent_id == Some(sid))
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    let blocks = Memo::new(move |_| {
        ctx.detail.with(|item| {
            item.as_ref()
                .map_or_else(Vec::new, |loaded| loaded.blocks.clone())
        })
    });
    let streaming_tails = Memo::new(move |_| {
        ctx.detail.with(|item| {
            item.as_ref()
                .map_or_else(Vec::new, |loaded| loaded.streaming_tails.clone())
        })
    });
    let active_working = Memo::new(move |_| {
        summary_subagent.with(|item| {
            item.as_ref()
                .is_some_and(|sub| sub.status == ManagerSubagentStatus::Running)
        })
    });
    let noop_edit = Callback::new(|_: (Option<i64>, String)| {});
    let noop_fork = Callback::new(|_: i64| {});
    let noop_branch = Callback::new(|_: BranchIntoDraftRequest| {});
    let noop_recover = Callback::new(|_: (i64, RecoverManagerTurnMode)| {});
    DrawerViewState {
        summary_subagent,
        child_subagents,
        blocks,
        streaming_tails,
        active_working,
        empty_run_status: Memo::new(|_| None),
        empty_conv_id: Memo::new(|_| None),
        read_only_callbacks: SpineCallbacks {
            edit_fork: noop_edit,
            rerun_fork: noop_fork,
            branch_into_draft: noop_branch,
            recover_turn: noop_recover,
            open_task: ctx.on_open_task,
            show_toast: ctx.show_toast,
        },
    }
}
