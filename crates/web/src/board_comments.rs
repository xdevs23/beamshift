// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};

use beamshift_contracts::{
    AuthorKindWire, CommentBlockRecord, CreateTaskCommentRequest, TaskCommentRecord, TaskTrackWire,
};
use leptos::html::Input;
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::KeyboardEvent;

use crate::access::{AccessCtx, can_project_memo};
use crate::api::{self, encode_path_segment};
use crate::attachment_blocks::{AttachmentBlockItem, AttachmentBlockList};
use crate::attachment_drop::DragDropState;
use crate::board_fields::{SaveError, SaveFailure, SaveIndicator, SaveState, run_save};
use crate::board_form::{AuthorBadge, blur_event_target};
use crate::board_state::BoardCtx;
use crate::draft_sync::{DraftSyncController, DraftSyncTarget, SyncedTextarea};
use crate::icons::{IconPaperclip, IconReply, IconTrash};
use crate::markdown::{MarkdownFileScope, render_markdown};
use crate::sessions::format_relative_age;
use crate::staged_attachments::{
    StagedAttachmentController, StagedAttachmentEndpoint, attach_picked_files, handle_staged_drop,
    handle_staged_paste, send_block_reason,
};
use crate::staged_attachments_ui::{ComposerDropOverlay, StagedAttachmentStrip};
use crate::styles::{BTN, BTN_PRIMARY, FIELD, ROW_ACTION};

const BOARD_ATTACHMENT_ENDPOINT: StagedAttachmentEndpoint = StagedAttachmentEndpoint {
    upload: board_attachments_url,
    delete: board_attachment_delete_url,
    preview: None,
};

fn board_attachments_url(project_id: Option<&str>) -> String {
    format!(
        "/api/projects/{}/board/attachments",
        encode_path_segment(project_id.unwrap_or_default())
    )
}

fn board_attachment_delete_url(project_id: Option<&str>, attachment_id: &str) -> String {
    format!(
        "{}/{}",
        board_attachments_url(project_id),
        encode_path_segment(attachment_id)
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CommentThread {
    root: TaskCommentRecord,
    replies: Vec<TaskCommentRecord>,
}

enum RenderedCommentSegment {
    Text(String),
    Attachments(Vec<AttachmentBlockItem>),
}

fn group_comment_blocks(blocks: &[CommentBlockRecord]) -> Vec<RenderedCommentSegment> {
    let mut segments = Vec::new();
    for block in blocks {
        match block {
            CommentBlockRecord::Text { content } => {
                segments.push(RenderedCommentSegment::Text(content.clone()));
            }
            CommentBlockRecord::Attachment { id, attachment } => {
                let item = AttachmentBlockItem::from_id_and_dto(id.clone(), attachment.clone());
                if let Some(RenderedCommentSegment::Attachments(group)) = segments.last_mut() {
                    group.push(item);
                } else {
                    segments.push(RenderedCommentSegment::Attachments(vec![item]));
                }
            }
            CommentBlockRecord::Unknown => {}
        }
    }
    segments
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
    let can_write = can_project_memo(ctx.project_id, AccessCtx::can_project_board_write);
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
                                can_write=can_write
                            />
                        }
                    />
                </div>
            </Show>
            <Show when=move || can_write.get()>
                <TaskCommentComposer ctx=ctx task_id=task_id track=Some(track) />
            </Show>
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
    can_write: Memo<bool>,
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
        (target == root_id || reply_ids.with(|ids| ids.contains(&target))).then_some(target)
    });
    let close_reply = Callback::new(move |()| replying_to.set(None));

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
                can_write=can_write
            />
            <Show when=move || reply_ids.with(|ids| !ids.is_empty()) || (can_write.get() && active_reply_target.get().is_some())>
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
                                    can_write=can_write
                                />
                            }
                        }
                    />
                    {move || can_write.get().then(|| active_reply_target.get().map(|parent_id| view! {
                        <TaskCommentComposer
                            ctx=ctx
                            task_id=task_id
                            parent_comment_id=Some(parent_id)
                            on_cancel=Some(close_reply)
                        />
                    }))}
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
    can_write: Memo<bool>,
) -> impl IntoView {
    let project_id = StoredValue::new(ctx.project_id.get_untracked().unwrap_or_default());
    let project_root = StoredValue::new(ctx.project_root.get_untracked().unwrap_or_default());
    let attachment_base_url = Memo::new(move |_| {
        ctx.project_id
            .get()
            .filter(|pid| !pid.is_empty())
            .map(|pid| board_attachments_url(Some(&pid)))
    });

    view! {
        <div class="group flex flex-col gap-[5px]">
            <CommentCardHeader
                ctx=ctx
                comment_id=comment_id
                comment=comment
                comments=comments
                replying_to=replying_to
                removal=removal
                now_secs=now_secs
                can_write=can_write
            />
            <CommentCardBlocks
                comment=comment
                project_id=project_id
                project_root=project_root
                attachment_base_url=attachment_base_url
            />
        </div>
    }
}

#[component]
fn CommentCardHeader(
    ctx: BoardCtx,
    comment_id: i64,
    comment: Memo<Option<TaskCommentRecord>>,
    comments: Memo<Vec<TaskCommentRecord>>,
    replying_to: RwSignal<Option<i64>>,
    removal: RwSignal<SaveState>,
    now_secs: ReadSignal<u64>,
    can_write: Memo<bool>,
) -> impl IntoView {
    let can_delete = Memo::new(move |_| {
        can_write.get()
            && comment.with(|current| {
                current
                    .as_ref()
                    .is_some_and(|record| record.author_kind == AuthorKindWire::User)
            })
    });

    view! {
        <div class="flex items-center gap-[7px] min-h-[22px]">
            {move || comment.get().map(|record| view! {
                <AuthorBadge
                    kind=record.author_kind
                    label=record.author_label
                    actor_link_id=record.actor_link_id
                    actor_link_label=record.actor_link_label
                />
            })}
            <Show when=move || can_write.get()>
                <button
                    type="button"
                    class="inline-flex items-center gap-1 h-[22px] px-1.5 rounded-md text-[11.5px] font-medium text-text-muted hover:bg-hover hover:text-text-strong cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus"
                    on:click=move |_| {
                        let mut opened = false;
                        replying_to.update(|current| {
                            if *current == Some(comment_id) {
                                *current = None;
                            } else {
                                *current = Some(comment_id);
                                opened = true;
                            }
                        });
                        if opened {
                            ctx.mark_edited();
                        }
                    }
                >
                    <IconReply class="!w-3 !h-3" />
                    <span>"Reply"</span>
                </button>
            </Show>
            <span class="ml-auto text-[11.5px] text-text-muted tabular-nums whitespace-nowrap">
                {move || comment.with(|current| {
                    current
                        .as_ref()
                        .map_or_else(String::new, |record| format_relative_age(record.created_at, now_secs.get()))
                })}
            </span>
            <Show when=move || can_delete.get()>
                <CommentDeleteButton ctx=ctx comment_id=comment_id comments=comments removal=removal />
            </Show>
        </div>
    }
}

#[component]
fn CommentDeleteButton(
    ctx: BoardCtx,
    comment_id: i64,
    comments: Memo<Vec<TaskCommentRecord>>,
    removal: RwSignal<SaveState>,
) -> impl IntoView {
    let confirming_delete = RwSignal::new(false);
    let reply_count = Memo::new(move |_| comments.with(|list| descendant_count(list, comment_id)));
    let is_confirming = Memo::new(move |_| reply_count.get() > 0 && confirming_delete.get());
    let delete_label = Memo::new(move |_| {
        if is_confirming.get() {
            let count = reply_count.get();
            let noun = if count == 1 { "reply" } else { "replies" };
            format!("Click again to delete comment and {count} {noun}")
        } else {
            String::from("Delete comment")
        }
    });

    view! {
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
                    ctx.mark_edited();
                    run_save(removal, api::delete_task_comment(comment_id));
                }
            }
        >
            <IconTrash class="!w-3.5 !h-3.5" />
            <Show when=move || is_confirming.get()>
                <span class="text-[11px] font-semibold whitespace-nowrap">"Delete?"</span>
            </Show>
        </button>
    }
}

#[component]
fn CommentCardBlocks(
    comment: Memo<Option<TaskCommentRecord>>,
    project_id: StoredValue<String>,
    project_root: StoredValue<String>,
    attachment_base_url: Memo<Option<String>>,
) -> impl IntoView {
    view! {
        {move || comment.with(|current| {
            current.as_ref().map(|record| {
                let segments = group_comment_blocks(&record.blocks);
                view! {
                    <div class="flex flex-col gap-2 min-w-0">
                        {segments
                            .into_iter()
                            .map(|segment| match segment {
                                RenderedCommentSegment::Text(content) => {
                                    project_id.with_value(|pid| {
                                        project_root.with_value(|root| {
                                            render_markdown(
                                                &content,
                                                MarkdownFileScope::project(pid, root),
                                                "text-[13px] leading-[1.5] text-text gap-1.5",
                                            )
                                        })
                                    })
                                    .into_any()
                                }
                                RenderedCommentSegment::Attachments(items) => view! {
                                    <AttachmentBlockList
                                        attachments=items
                                        base_url=attachment_base_url
                                    />
                                }
                                .into_any(),
                            })
                            .collect_view()}
                    </div>
                }
            })
        })}
    }
}

struct ComposerPresentation {
    container_class: &'static str,
    textarea_min_height: &'static str,
    placeholder: &'static str,
    aria_label: &'static str,
    submit_label: &'static str,
    saving_label: &'static str,
}

const fn composer_presentation(is_reply: bool) -> ComposerPresentation {
    if is_reply {
        ComposerPresentation {
            container_class: "relative flex flex-col gap-[7px] p-[9px] rounded-[9px] bg-well shadow-[inset_0_0_0_1px_var(--border-strong)]",
            textarea_min_height: "min-h-[62px]",
            placeholder: "Reply to thread (Markdown, paste or drop files)",
            aria_label: "Reply to thread",
            submit_label: "Reply",
            saving_label: "Replying…",
        }
    } else {
        ComposerPresentation {
            container_class: "relative flex flex-col gap-2 mt-0.5 rounded-[12px]",
            textarea_min_height: "min-h-[64px]",
            placeholder: "Write a comment (Markdown, paste or drop files)",
            aria_label: "Write a comment",
            submit_label: "Comment",
            saving_label: "Posting…",
        }
    }
}

#[derive(Clone, Copy)]
struct CommentSubmitContext {
    ctx: BoardCtx,
    task_id: i64,
    parent_comment_id: Option<i64>,
    body: RwSignal<String>,
    draft_sync: DraftSyncController,
    save: RwSignal<SaveState>,
    is_saving: Memo<bool>,
    send_block: Memo<Option<&'static str>>,
    attachments: StagedAttachmentController,
    on_success: Option<Callback<()>>,
}

fn submit_comment(submit: &CommentSubmitContext) {
    let submit = *submit;
    if submit.is_saving.get_untracked() {
        return;
    }
    if let Some(reason) = submit.send_block.get_untracked() {
        submit.ctx.show_toast.run((
            String::from(reason),
            submit.attachments.has_failed_untracked(),
        ));
        return;
    }
    let raw_body = submit.body.get_untracked();
    let draft_revision = Some(submit.draft_sync.synced_revision().unwrap_or(0));
    submit.draft_sync.cancel_pending_timer();
    submit.save.set(SaveState::Saving);
    let staged = submit.attachments.take_ready_for_send();
    let attachment_ids = staged.attachment_ids();
    let trimmed_body = (!raw_body.trim().is_empty()).then_some(raw_body);
    if trimmed_body.is_none() && attachment_ids.is_empty() {
        submit.save.set(SaveState::Idle);
        return;
    }
    submit.ctx.mark_edited();
    let payload = CreateTaskCommentRequest {
        parent_comment_id: submit.parent_comment_id,
        body: trimmed_body,
        attachment_ids,
        draft_revision,
    };
    spawn_local(async move {
        let outcome = api::create_task_comment(submit.task_id, &payload).await;
        if submit.save.is_disposed() {
            if outcome.is_err() {
                staged.discard_on_server();
            }
            return;
        }
        match outcome {
            Ok(_) => {
                drop(staged);
                submit.body.set(String::new());
                submit.draft_sync.clear_now(false);
                submit.save.set(SaveState::Idle);
                if let Some(on_success) = submit.on_success {
                    on_success.run(());
                }
            }
            Err(err) => {
                submit.attachments.restore_after_failed_send(staged);
                submit
                    .save
                    .set(SaveState::Failed(SaveFailure::Request(err)));
            }
        }
    });
}

#[component]
fn TaskCommentComposer(
    ctx: BoardCtx,
    task_id: i64,
    #[prop(default = None)] parent_comment_id: Option<i64>,
    #[prop(default = None)] track: Option<Signal<TaskTrackWire>>,
    #[prop(default = None)] on_cancel: Option<Callback<()>>,
) -> impl IntoView {
    let style = composer_presentation(parent_comment_id.is_some());
    let body = RwSignal::new(String::new());
    let save = RwSignal::new(SaveState::Idle);
    let is_saving = Memo::new(move |_| save.with(SaveState::is_saving));
    let scope = Memo::new(move |_| {
        ctx.project_id
            .get()
            .filter(|pid| !pid.is_empty())
            .map(crate::chat_role::ChatScope::Project)
    });
    let attachments = StagedAttachmentController::new_persistent_single(
        scope,
        BOARD_ATTACHMENT_ENDPOINT,
        ctx.show_toast,
    );
    let draft_target = Memo::new(move |_| {
        ctx.project_id
            .get()
            .filter(|pid| !pid.is_empty())
            .map(|pid| DraftSyncTarget::for_board_comment(&pid, task_id, parent_comment_id))
    });
    let draft_sync = DraftSyncController::new(draft_target);
    draft_sync.set_on_remote(move |update| {
        let next_body = update
            .as_ref()
            .map_or_else(String::new, |item| item.snapshot.body.clone());
        if !body.is_disposed() && body.get_untracked() != next_body {
            body.set(next_body);
        }
        if let Some(current_scope) = scope.try_get_untracked().flatten() {
            let remote_attachments = update.map_or_else(Vec::new, |item| item.attachments);
            attachments
                .hydrate_single_server_attachments(current_scope.project_id(), remote_attachments);
        }
    });
    let sync_attachments = Effect::new(move |_| {
        let ready_ids = attachments.ready_attachment_ids();
        if !is_saving.get() {
            draft_sync.set_attachment_ids(ready_ids);
        }
    });
    let promote_on_attach = Effect::new(move |_| {
        if attachments.has_any() {
            ctx.mark_edited();
        }
    });
    on_cleanup(move || {
        sync_attachments.stop();
        promote_on_attach.stop();
    });
    let drop_state = DragDropState::new();
    let send_block = Memo::new(move |_| {
        send_block_reason(attachments.has_uploading(), attachments.has_failed())
    });
    let has_payload =
        Memo::new(move |_| body.with(|text| !text.trim().is_empty()) || attachments.has_ready());
    let can_submit =
        Memo::new(move |_| has_payload.get() && send_block.get().is_none() && !is_saving.get());
    let submit_ctx = CommentSubmitContext {
        ctx,
        task_id,
        parent_comment_id,
        body,
        draft_sync,
        save,
        is_saving,
        send_block,
        attachments,
        on_success: on_cancel,
    };

    view! {
        <div
            class=style.container_class
            on:dragenter=move |event| {
                if !is_saving.get_untracked() {
                    drop_state.handle_drag_enter(&event);
                }
            }
            on:dragover=move |event| {
                if !is_saving.get_untracked() {
                    DragDropState::handle_drag_over(&event);
                }
            }
            on:dragleave=move |event| drop_state.handle_drag_leave(&event)
            on:drop=move |event| handle_staged_drop(drop_state, attachments, is_saving, &event)
        >
            <ComposerDropOverlay active=drop_state.active />
            <StagedAttachmentStrip attachments=attachments disabled=is_saving />
            <SyncedTextarea
                local_text=Signal::from(body)
                synced_text=draft_sync.synced_body()
                textarea_class=format!("block w-full {} px-[11px] py-[7px] rounded-[9px] resize-y disabled:opacity-60 {FIELD}", style.textarea_min_height)
                mirror_class=format!("block w-full {} px-[11px] py-[7px] rounded-[9px] text-[13.5px] max-md:text-[15px] leading-[1.5]", style.textarea_min_height)
                placeholder=style.placeholder
                aria_label=style.aria_label
                disabled=Signal::from(is_saving)
                on_input=Callback::new(move |next: String| {
                    ctx.mark_edited();
                    if save.with_untracked(|state| matches!(state, SaveState::Failed(_))) {
                        save.set(SaveState::Idle);
                    }
                    body.set(next.clone());
                    draft_sync.set_body(next);
                })
                on_blur=Callback::new(move |()| draft_sync.flush_now())
                on_composing_change=Callback::new(move |composing| draft_sync.set_composing(composing))
                on_paste=Callback::new(move |event| handle_staged_paste(attachments, is_saving, &event))
                on_keydown=Callback::new(move |event: KeyboardEvent| match event.key().as_str() {
                    "Enter" if event.ctrl_key() || event.meta_key() => {
                        event.prevent_default();
                        submit_comment(&submit_ctx);
                    }
                    "Escape" => {
                        event.stop_propagation();
                        if let Some(cancel) = on_cancel
                            && !has_payload.get_untracked()
                            && !attachments.has_any()
                        {
                            cancel.run(());
                        } else {
                            blur_event_target(&event);
                        }
                    }
                    _ => {}
                })
            />
            <SaveError state=save />
            <ComposerFooter
                attachments=attachments
                is_saving=is_saving
                can_submit=can_submit
                send_block=send_block
                track=track
                on_cancel=on_cancel
                submit_label=style.submit_label
                saving_label=style.saving_label
                on_submit=Callback::new(move |()| submit_comment(&submit_ctx))
            />
        </div>
    }
}

#[component]
fn ComposerFooter(
    attachments: StagedAttachmentController,
    is_saving: Memo<bool>,
    can_submit: Memo<bool>,
    send_block: Memo<Option<&'static str>>,
    track: Option<Signal<TaskTrackWire>>,
    on_cancel: Option<Callback<()>>,
    submit_label: &'static str,
    saving_label: &'static str,
    on_submit: Callback<()>,
) -> impl IntoView {
    view! {
        <div class="flex items-center justify-between gap-2">
            <div class="flex items-center gap-2 min-w-0 overflow-hidden">
                <ComposerAttachButton attachments=attachments is_saving=is_saving />
                {track.map(|track_signal| view! { <ComposerTrackHint track=track_signal /> })}
            </div>
            <div class="flex items-center gap-[7px] flex-none">
                {on_cancel.map(|cancel| view! {
                    <button
                        type="button"
                        class=format!("{BTN} !min-h-[30px] max-md:!min-h-10 !px-2.5 !text-[12.5px] !rounded-lg")
                        disabled=move || is_saving.get()
                        on:click=move |_| cancel.run(())
                    >
                        "Cancel"
                    </button>
                })}
                <button
                    type="button"
                    class=format!("{BTN_PRIMARY} !min-h-[30px] max-md:!min-h-10 !px-[11px] !text-[12.5px] !rounded-lg flex-none")
                    disabled=move || !can_submit.get()
                    title=move || send_block.get().unwrap_or("")
                    on:click=move |_| on_submit.run(())
                >
                    {move || if is_saving.get() { saving_label } else { submit_label }}
                </button>
            </div>
        </div>
    }
}

#[component]
fn ComposerAttachButton(
    attachments: StagedAttachmentController,
    is_saving: Memo<bool>,
) -> impl IntoView {
    let file_picker_ref = NodeRef::<Input>::new();
    view! {
        <input
            node_ref=file_picker_ref
            type="file"
            multiple
            disabled=move || is_saving.get()
            class="hidden"
            tabindex="-1"
            aria-hidden="true"
            on:change=move |_| {
                attach_picked_files(&file_picker_ref, attachments, is_saving.get_untracked());
            }
        />
        <button
            type="button"
            disabled=move || is_saving.get()
            aria-label="Attach files"
            title="Attach files"
            class="w-[30px] h-[30px] rounded-lg grid place-items-center bg-hover hover:bg-active text-text-muted hover:text-text-strong flex-none cursor-pointer disabled:opacity-45 disabled:cursor-default transition-colors"
            on:click=move |_| {
                if !is_saving.get_untracked()
                    && let Some(picker) = file_picker_ref.get_untracked()
                {
                    picker.click();
                }
            }
        >
            <IconPaperclip class="!w-3.5 !h-3.5" />
        </button>
    }
}

#[component]
fn ComposerTrackHint(track: Signal<TaskTrackWire>) -> impl IntoView {
    view! {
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
    }
}
