// SPDX-License-Identifier: AGPL-3.0-only

use std::rc::Rc;

use beamshift_contracts::{
    ChatSubscriptionScope, ManagerBlocksTailResponse, ManagerConversationResponse,
};
use leptos::prelude::*;

use super::loading_state::{ConversationFetchStart, ConversationLoadContext};
use super::pagination::{
    IncrementalTailTarget, resolve_incremental_tail_target, tail_requires_full_reload,
};
use super::{
    ConversationLoaderCtx, OlderBlocksReset, apply_incremental_tail_update,
    spawn_conversation_fetch_loop,
};
use crate::chat_role::{ChatScope, ChatSurfaceRole};
use crate::socket::{ConversationSubGuard, SocketCtx};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LoaderTrigger {
    pub(super) context: ConversationLoadContext,
    pub(super) retry_seq: u64,
    pub(super) local_refresh: u64,
}

struct LiveConversation {
    conversation_id: i64,
    guard: ConversationSubGuard,
}

#[derive(Default)]
struct LiveTailState {
    current: Option<LiveConversation>,
    applied_count: u64,
}

#[derive(Clone, Copy)]
pub(super) struct LiveTail {
    state: StoredValue<LiveTailState, LocalStorage>,
}

impl LiveTail {
    pub(super) fn new() -> Self {
        Self {
            state: StoredValue::new_local(LiveTailState::default()),
        }
    }

    pub(super) fn is_live(self) -> bool {
        self.state
            .try_with_value(|state| {
                state
                    .current
                    .as_ref()
                    .is_some_and(|live| live.guard.is_live())
            })
            .unwrap_or(false)
    }

    pub(super) fn applied_count(self) -> u64 {
        self.state
            .try_with_value(|state| state.applied_count)
            .unwrap_or(0)
    }

    fn record_applied(self) {
        if !self.state.is_disposed() {
            self.state.update_value(|state| {
                state.applied_count = state.applied_count.wrapping_add(1);
            });
        }
    }

    pub(super) fn restart(self, snapshot: ReadSignal<Option<ManagerConversationResponse>>) {
        let loaded = snapshot
            .try_with_untracked(|snap| snap.as_ref().and_then(loaded_conversation))
            .flatten();
        let Some(loaded) = loaded.filter(|_| !self.state.is_disposed()) else {
            return;
        };
        self.state.with_value(|state| {
            if let Some(live) = &state.current
                && live.conversation_id == loaded.conversation_id
            {
                live.guard.restart_after(subscription_watermark(loaded));
            }
        });
    }

    pub(super) fn restart_if_inactive(
        self,
        snapshot: ReadSignal<Option<ManagerConversationResponse>>,
    ) {
        if !self.is_live() {
            self.restart(snapshot);
        }
    }

    fn follow(self, next: Option<LiveConversation>) {
        if !self.state.is_disposed() {
            self.state.update_value(|state| state.current = next);
        }
    }
}

fn loaded_conversation(snapshot: &ManagerConversationResponse) -> Option<IncrementalTailTarget> {
    snapshot
        .active_conversation
        .as_ref()
        .map(|active| IncrementalTailTarget {
            conversation_id: active.id,
            after_block_id: snapshot.history.newest_loaded_block_id,
        })
}

fn subscription_watermark(target: IncrementalTailTarget) -> i64 {
    target.after_block_id.unwrap_or(0)
}

fn subscription_scope(role: ChatSurfaceRole, scope: &ChatScope) -> Option<ChatSubscriptionScope> {
    match (role, scope) {
        (ChatSurfaceRole::Manager, ChatScope::Project(project_id)) => {
            Some(ChatSubscriptionScope::Manager {
                project_id: project_id.clone(),
            })
        }
        (ChatSurfaceRole::CodingSession, ChatScope::Project(project_id)) => {
            Some(ChatSubscriptionScope::Coding {
                project_id: project_id.clone(),
            })
        }
        (ChatSurfaceRole::ScratchSession, ChatScope::Scratch) => {
            Some(ChatSubscriptionScope::Scratch)
        }
        (ChatSurfaceRole::Manager | ChatSurfaceRole::CodingSession, ChatScope::Scratch)
        | (ChatSurfaceRole::ScratchSession, ChatScope::Project(_)) => None,
    }
}

fn loaded_target(
    loader: ConversationLoaderCtx,
    context: &ConversationLoadContext,
) -> Option<IncrementalTailTarget> {
    loader
        .snapshot
        .try_with_untracked(|snap| {
            loader.controller.state_signal().with_untracked(|state| {
                resolve_incremental_tail_target(context, false, snap.as_ref(), state)
            })
        })
        .flatten()
}

fn current_context(loader: ConversationLoaderCtx) -> Option<ConversationLoadContext> {
    Some(ConversationLoadContext::new(
        loader.scope.try_get_untracked().flatten()?,
        loader.thread_target.try_get_untracked()?,
        loader.thread_epoch.try_get_untracked()?,
    ))
}

fn accept_live_tail(
    loader: ConversationLoaderCtx,
    older_blocks_reset: OlderBlocksReset,
    tail: ManagerBlocksTailResponse,
) {
    let Some(context) = current_context(loader) else {
        return;
    };
    let Some(target) = loaded_target(loader, &context) else {
        return;
    };
    if target.conversation_id != tail.conversation_id {
        return;
    }
    if !tail_requires_full_reload(&context, target.conversation_id, &tail)
        && let Some(applied) = apply_incremental_tail_update(&context, tail, loader)
    {
        if applied {
            loader.live_tail.record_applied();
        }
        return;
    }
    if let Some(generation) = loader
        .controller
        .begin_fetch(context.clone(), ConversationFetchStart::Background)
    {
        spawn_conversation_fetch_loop(loader, older_blocks_reset, context, generation, true);
    }
}

pub(super) fn setup_live_tail(loader: ConversationLoaderCtx, older_blocks_reset: OlderBlocksReset) {
    let Some(socket) = use_context::<SocketCtx>() else {
        return;
    };
    let followed = Memo::new(move |_| {
        let scope = loader.scope.get()?;
        let context = ConversationLoadContext::new(
            scope,
            loader.thread_target.get(),
            loader.thread_epoch.get(),
        );
        let target = loader.snapshot.with(|snap| {
            loader.controller.state_signal().with(|state| {
                resolve_incremental_tail_target(&context, false, snap.as_ref(), state)
            })
        })?;
        Some((
            subscription_scope(loader.role, &context.scope)?,
            target.conversation_id,
        ))
    });
    let follow_effect = Effect::new(move |_| {
        loader.live_tail.follow(None);
        let Some((scope, conversation_id)) = followed.get() else {
            return;
        };
        let Some(target) = current_context(loader)
            .and_then(|context| loaded_target(loader, &context))
            .filter(|target| target.conversation_id == conversation_id)
        else {
            return;
        };
        loader
            .live_tail
            .follow(socket.handle().map(|handle| LiveConversation {
                conversation_id,
                guard: handle.subscribe_conversation(
                    scope,
                    conversation_id,
                    subscription_watermark(target),
                    Rc::new(move |tail| accept_live_tail(loader, older_blocks_reset, tail)),
                ),
            }));
    });
    on_cleanup(move || {
        follow_effect.stop();
        loader.live_tail.follow(None);
    });
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::ChatSubscriptionScope;

    use super::{IncrementalTailTarget, subscription_scope, subscription_watermark};
    use crate::chat_role::{ChatScope, ChatSurfaceRole};

    #[test]
    fn each_chat_surface_subscribes_only_to_its_own_scope() {
        let project = ChatScope::Project(String::from("proj-1"));
        let project_id = String::from("proj-1");
        assert_eq!(
            subscription_scope(ChatSurfaceRole::Manager, &project),
            Some(ChatSubscriptionScope::Manager {
                project_id: project_id.clone()
            })
        );
        assert_eq!(
            subscription_scope(ChatSurfaceRole::CodingSession, &project),
            Some(ChatSubscriptionScope::Coding { project_id })
        );
        assert_eq!(
            subscription_scope(ChatSurfaceRole::ScratchSession, &ChatScope::Scratch),
            Some(ChatSubscriptionScope::Scratch)
        );
        assert_eq!(
            subscription_scope(ChatSurfaceRole::Manager, &ChatScope::Scratch),
            None
        );
        assert_eq!(
            subscription_scope(ChatSurfaceRole::ScratchSession, &project),
            None
        );
    }

    #[test]
    fn conversation_without_blocks_subscribes_from_the_beginning() {
        let empty = IncrementalTailTarget {
            conversation_id: 7,
            after_block_id: None,
        };
        assert_eq!(subscription_watermark(empty), 0);
        assert_eq!(
            subscription_watermark(IncrementalTailTarget {
                after_block_id: Some(12),
                ..empty
            }),
            12
        );
    }
}
