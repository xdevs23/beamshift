// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};

use beamshift_contracts::{
    AuthorKindWire, CreateTaskCommentRequest, TaskCommentRecord, TaskTrackWire,
};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::KeyboardEvent;

use crate::api;
use crate::board_fields::{SaveError, SaveFailure, SaveIndicator, SaveState, run_save};
use crate::board_form::{AuthorBadge, blur_event_target};
use crate::board_state::BoardCtx;
use crate::icons::{IconReply, IconTrash};
use crate::markdown::render_markdown;
use crate::sessions::format_relative_age;
use crate::styles::{BTN, BTN_PRIMARY, FIELD, ROW_ACTION};

#[derive(Debug, Clone, PartialEq, Eq)]
struct CommentThread {
    root: TaskCommentRecord,
    replies: Vec<TaskCommentRecord>,
}

fn build_comment_threads(comments: &[TaskCommentRecord]) -> Vec<CommentThread> {
    let parent_by_id: HashMap<i64, Option<i64>> = comments
        .iter()
        .map(|comment| (comment.id, comment.parent_comment_id))
        .collect();

    let mut roots = Vec::new();
    let mut replies_by_root: HashMap<i64, Vec<TaskCommentRecord>> = HashMap::new();

    for comment in comments {
        let root_id = resolve_root_id(comment.id, &parent_by_id);
        if root_id == comment.id {
            roots.push(comment.clone());
        } else {
            replies_by_root
                .entry(root_id)
                .or_default()
                .push(comment.clone());
        }
    }

    roots.sort_by_key(|comment| (comment.created_at, comment.id));
    roots
        .into_iter()
        .map(|root| {
            let mut replies = replies_by_root.remove(&root.id).unwrap_or_default();
            replies.sort_by_key(|comment| (comment.created_at, comment.id));
            CommentThread { root, replies }
        })
        .collect()
}

fn resolve_root_id(start_id: i64, parent_by_id: &HashMap<i64, Option<i64>>) -> i64 {
    let mut current = start_id;
    let mut visited = HashSet::from([start_id]);
    while let Some(Some(parent)) = parent_by_id.get(&current) {
        if !parent_by_id.contains_key(parent) {
            break;
        }
        if !visited.insert(*parent) {
            return start_id;
        }
        current = *parent;
    }
    current
}

fn descendant_count(comments: &[TaskCommentRecord], comment_id: i64) -> usize {
    let mut children: HashMap<i64, Vec<i64>> = HashMap::new();
    for comment in comments {
        if let Some(parent) = comment.parent_comment_id {
            children.entry(parent).or_default().push(comment.id);
        }
    }
    let mut visited = HashSet::from([comment_id]);
    let mut stack = vec![comment_id];
    while let Some(id) = stack.pop() {
        if let Some(next) = children.get(&id) {
            for &child in next {
                if visited.insert(child) {
                    stack.push(child);
                }
            }
        }
    }
    visited.len().saturating_sub(1)
}

#[component]
pub fn TaskCommentSection(
    ctx: BoardCtx,
    task_id: i64,
    track: Signal<TaskTrackWire>,
    now_secs: ReadSignal<u64>,
) -> impl IntoView {
    let replying_to = RwSignal::new(Option::<i64>::None);
    let removal = RwSignal::new(SaveState::Idle);
    let comments = ctx.task_items(
        task_id,
        |snapshot| &snapshot.comments,
        |comment| comment.task_id,
    );
    let threads = Memo::new(move |_| comments.with(|list| build_comment_threads(list)));
    let root_ids = Memo::new(move |_| {
        threads.with(|list| list.iter().map(|thread| thread.root.id).collect::<Vec<_>>())
    });

    view! {
        <section class="flex flex-col gap-[9px]">
            <div class="flex items-center gap-2 min-h-[22px]">
                <h3 class="text-[13px] font-semibold text-text-strong">"Comments"</h3>
                <span class="text-[12px] text-text-muted tabular-nums">
                    {move || comments.with(Vec::len)}
                </span>
                <span class="ml-auto"><SaveIndicator state=removal /></span>
            </div>
            <SaveError state=removal />
            <Show
                when=move || root_ids.with(|list| !list.is_empty())
                fallback=|| view! {
                    <p class="text-[12.5px] text-text-muted">"No comments yet."</p>
                }
            >
                <div class="flex flex-col gap-3">
                    <For
                        each=move || root_ids.get()
                        key=|id| *id
                        children=move |root_id| view! {
                            <CommentThreadView
                                ctx=ctx
                                task_id=task_id
                                root_id=root_id
                                comments=comments
                                threads=threads
                                replying_to=replying_to
                                removal=removal
                                now_secs=now_secs
                            />
                        }
                    />
                </div>
            </Show>
            <CommentComposer task_id=task_id track=track />
        </section>
    }
}

#[component]
fn CommentThreadView(
    ctx: BoardCtx,
    task_id: i64,
    root_id: i64,
    comments: Memo<Vec<TaskCommentRecord>>,
    threads: Memo<Vec<CommentThread>>,
    replying_to: RwSignal<Option<i64>>,
    removal: RwSignal<SaveState>,
    now_secs: ReadSignal<u64>,
) -> impl IntoView {
    let root = Memo::new(move |_| {
        threads.with(|list| {
            list.iter()
                .find(|thread| thread.root.id == root_id)
                .map(|thread| thread.root.clone())
        })
    });
    let replies = Memo::new(move |_| {
        threads.with(|list| {
            list.iter()
                .find(|thread| thread.root.id == root_id)
                .map_or_else(Vec::new, |thread| thread.replies.clone())
        })
    });
    let reply_ids = Memo::new(move |_| {
        replies.with(|list| list.iter().map(|reply| reply.id).collect::<Vec<_>>())
    });
    let active_reply_target = Memo::new(move |_| {
        let target = replying_to.get()?;
        if target == root_id || reply_ids.with(|ids| ids.contains(&target)) {
            Some(target)
        } else {
            None
        }
    });

    view! {
        <div class="flex flex-col gap-2">
            <CommentCard
                ctx=ctx
                comment_id=root_id
                comment=root
                comments=comments
                replying_to=replying_to
                removal=removal
                now_secs=now_secs
            />
            <Show when=move || reply_ids.with(|ids| !ids.is_empty()) || active_reply_target.get().is_some()>
                <div class="ml-2.5 pl-3 border-l-[1.5px] border-divider flex flex-col gap-[9px]">
                    <For
                        each=move || reply_ids.get()
                        key=|id| *id
                        children=move |reply_id| {
                            let reply = Memo::new(move |_| {
                                replies.with(|list| {
                                    list.iter().find(|item| item.id == reply_id).cloned()
                                })
                            });
                            view! {
                                <CommentCard
                                    ctx=ctx
                                    comment_id=reply_id
                                    comment=reply
                                    comments=comments
                                    replying_to=replying_to
                                    removal=removal
                                    now_secs=now_secs
                                />
                            }
                        }
                    />
                    {move || active_reply_target.get().map(|parent_id| view! {
                        <ReplyComposer
                            task_id=task_id
                            parent_comment_id=parent_id
                            replying_to=replying_to
                        />
                    })}
                </div>
            </Show>
        </div>
    }
}

#[component]
fn CommentCard(
    ctx: BoardCtx,
    comment_id: i64,
    comment: Memo<Option<TaskCommentRecord>>,
    comments: Memo<Vec<TaskCommentRecord>>,
    replying_to: RwSignal<Option<i64>>,
    removal: RwSignal<SaveState>,
    now_secs: ReadSignal<u64>,
) -> impl IntoView {
    let confirming_delete = RwSignal::new(false);
    let reply_count = Memo::new(move |_| comments.with(|list| descendant_count(list, comment_id)));
    let is_confirming = Memo::new(move |_| reply_count.get() > 0 && confirming_delete.get());
    let can_delete = Memo::new(move |_| {
        comment.with(|current| {
            current
                .as_ref()
                .is_some_and(|record| record.author_kind == AuthorKindWire::User)
        })
    });
    let delete_label = Memo::new(move |_| {
        if is_confirming.get() {
            let count = reply_count.get();
            let noun = if count == 1 { "reply" } else { "replies" };
            format!("Click again to delete comment and {count} {noun}")
        } else {
            String::from("Delete comment")
        }
    });
    let project_id = StoredValue::new(ctx.project_id.get_untracked().unwrap_or_default());
    let project_root = StoredValue::new(ctx.project_root.get_untracked().unwrap_or_default());

    view! {
        <div class="group flex flex-col gap-[5px]">
            <div class="flex items-center gap-[7px] min-h-[22px]">
                {move || comment.get().map(|record| view! {
                    <AuthorBadge kind=record.author_kind label=record.author_label />
                })}
                <button
                    type="button"
                    class="inline-flex items-center gap-1 h-[22px] px-1.5 rounded-md text-[11.5px] font-medium text-text-muted hover:bg-hover hover:text-text-strong cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus"
                    on:click=move |_| {
                        replying_to.update(|current| {
                            *current = if *current == Some(comment_id) {
                                None
                            } else {
                                Some(comment_id)
                            };
                        });
                    }
                >
                    <IconReply class="!w-3 !h-3" />
                    <span>"Reply"</span>
                </button>
                <span class="ml-auto text-[11.5px] text-text-muted tabular-nums whitespace-nowrap">
                    {move || comment.with(|current| {
                        current
                            .as_ref()
                            .map_or_else(String::new, |record| format_relative_age(record.created_at, now_secs.get()))
                    })}
                </span>
                <Show when=move || can_delete.get()>
                    <button
                        type="button"
                        class=move || {
                            if is_confirming.get() {
                                format!("{ROW_ACTION} !w-auto px-1.5 inline-flex items-center gap-1 !opacity-100 !bg-danger-bg !text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)]")
                            } else {
                                String::from(ROW_ACTION)
                            }
                        }
                        aria-label=move || delete_label.get()
                        title=move || delete_label.get()
                        on:blur=move |_| confirming_delete.set(false)
                        on:click=move |_| {
                            if reply_count.get_untracked() > 0 && !confirming_delete.get_untracked() {
                                confirming_delete.set(true);
                            } else {
                                confirming_delete.set(false);
                                run_save(removal, api::delete_task_comment(comment_id));
                            }
                        }
                    >
                        <IconTrash class="!w-3.5 !h-3.5" />
                        <Show when=move || is_confirming.get()>
                            <span class="text-[11px] font-semibold whitespace-nowrap">"Delete?"</span>
                        </Show>
                    </button>
                </Show>
            </div>
            {move || comment.with(|current| {
                current.as_ref().map(|record| {
                    project_id.with_value(|pid| {
                        project_root.with_value(|root| {
                            render_markdown(
                                &record.body,
                                pid,
                                root,
                                "text-[13px] leading-[1.5] text-text gap-1.5",
                            )
                        })
                    })
                })
            })}
        </div>
    }
}

#[component]
fn ReplyComposer(
    task_id: i64,
    parent_comment_id: i64,
    replying_to: RwSignal<Option<i64>>,
) -> impl IntoView {
    let body = RwSignal::new(String::new());
    let save = RwSignal::new(SaveState::Idle);
    let is_blank = Memo::new(move |_| body.with(|text| text.trim().is_empty()));

    let submit = move || {
        if is_blank.get_untracked() || save.with_untracked(SaveState::is_saving) {
            return;
        }
        let payload = CreateTaskCommentRequest {
            parent_comment_id: Some(parent_comment_id),
            body: body.get_untracked(),
        };
        save.set(SaveState::Saving);
        spawn_local(async move {
            let outcome = api::create_task_comment(task_id, &payload).await;
            if save.is_disposed() {
                return;
            }
            match outcome {
                Ok(_) => {
                    body.set(String::new());
                    save.set(SaveState::Idle);
                    replying_to.set(None);
                }
                Err(err) => save.set(SaveState::Failed(SaveFailure::Request(err))),
            }
        });
    };

    view! {
        <div class="flex flex-col gap-[7px] p-[9px] rounded-[9px] bg-well shadow-[inset_0_0_0_1px_var(--border-strong)]">
            <textarea
                class=format!("block w-full min-h-[62px] px-[11px] py-[7px] rounded-[9px] resize-y disabled:opacity-60 {FIELD}")
                placeholder="Reply to thread (Markdown)"
                aria-label="Reply to thread"
                prop:disabled=move || save.with(SaveState::is_saving)
                prop:value=move || body.get()
                on:input=move |event| {
                    if save.with_untracked(|state| matches!(state, SaveState::Failed(_))) {
                        save.set(SaveState::Idle);
                    }
                    body.set(event_target_value(&event));
                }
                on:keydown=move |event: KeyboardEvent| match event.key().as_str() {
                    "Enter" if event.ctrl_key() || event.meta_key() => {
                        event.prevent_default();
                        submit();
                    }
                    "Escape" => {
                        event.stop_propagation();
                        if is_blank.get_untracked() {
                            replying_to.set(None);
                        } else {
                            blur_event_target(&event);
                        }
                    }
                    _ => {}
                }
            ></textarea>
            <SaveError state=save />
            <div class="flex items-center justify-end gap-[7px]">
                <button
                    type="button"
                    class=format!("{BTN} !min-h-[30px] max-md:!min-h-10 !px-2.5 !text-[12.5px] !rounded-lg")
                    disabled=move || save.with(SaveState::is_saving)
                    on:click=move |_| replying_to.set(None)
                >
                    "Cancel"
                </button>
                <button
                    type="button"
                    class=format!("{BTN_PRIMARY} !min-h-[30px] max-md:!min-h-10 !px-[11px] !text-[12.5px] !rounded-lg")
                    disabled=move || is_blank.get() || save.with(SaveState::is_saving)
                    on:click=move |_| submit()
                >
                    {move || if save.with(SaveState::is_saving) { "Replying…" } else { "Reply" }}
                </button>
            </div>
        </div>
    }
}

#[component]
fn CommentComposer(task_id: i64, track: Signal<TaskTrackWire>) -> impl IntoView {
    let body = RwSignal::new(String::new());
    let save = RwSignal::new(SaveState::Idle);
    let is_blank = Memo::new(move |_| body.with(|text| text.trim().is_empty()));

    let submit = move || {
        if is_blank.get_untracked() || save.with_untracked(SaveState::is_saving) {
            return;
        }
        let payload = CreateTaskCommentRequest {
            parent_comment_id: None,
            body: body.get_untracked(),
        };
        save.set(SaveState::Saving);
        spawn_local(async move {
            let outcome = api::create_task_comment(task_id, &payload).await;
            if save.is_disposed() {
                return;
            }
            match outcome {
                Ok(_) => {
                    body.set(String::new());
                    save.set(SaveState::Idle);
                }
                Err(err) => save.set(SaveState::Failed(SaveFailure::Request(err))),
            }
        });
    };

    view! {
        <div class="flex flex-col gap-2 mt-0.5">
            <textarea
                class=format!("block w-full min-h-[64px] px-[11px] py-[7px] rounded-[9px] resize-y disabled:opacity-60 {FIELD}")
                placeholder="Write a comment (Markdown)"
                aria-label="Write a comment"
                prop:disabled=move || save.with(SaveState::is_saving)
                prop:value=move || body.get()
                on:input=move |event| {
                    if save.with_untracked(|state| matches!(state, SaveState::Failed(_))) {
                        save.set(SaveState::Idle);
                    }
                    body.set(event_target_value(&event));
                }
                on:keydown=move |event: KeyboardEvent| match event.key().as_str() {
                    "Enter" if event.ctrl_key() || event.meta_key() => {
                        event.prevent_default();
                        submit();
                    }
                    "Escape" => {
                        event.stop_propagation();
                        blur_event_target(&event);
                    }
                    _ => {}
                }
            ></textarea>
            <SaveError state=save />
            <div class="flex items-center justify-between gap-2">
                <span class="inline-flex items-center gap-1.5 text-[11.5px] text-text-muted min-w-0 overflow-hidden">
                    {move || if track.get() == TaskTrackWire::Orchestrated {
                        view! {
                            <span class="w-[7px] h-[7px] rounded-full flex-none bg-info" aria-hidden="true"></span>
                            <span class="overflow-hidden text-ellipsis whitespace-nowrap">"Orchestrated run context"</span>
                        }
                        .into_any()
                    } else {
                        view! {
                            <span class="w-[7px] h-[7px] rounded-full flex-none bg-live" aria-hidden="true"></span>
                            <span class="overflow-hidden text-ellipsis whitespace-nowrap">"Manual VM agents can reply here"</span>
                        }
                        .into_any()
                    }}
                </span>
                <button
                    type="button"
                    class=format!("{BTN_PRIMARY} !min-h-[30px] max-md:!min-h-10 !px-[11px] !text-[12.5px] !rounded-lg flex-none")
                    disabled=move || is_blank.get() || save.with(SaveState::is_saving)
                    on:click=move |_| submit()
                >
                    {move || if save.with(SaveState::is_saving) { "Posting…" } else { "Comment" }}
                </button>
            </div>
        </div>
    }
}
