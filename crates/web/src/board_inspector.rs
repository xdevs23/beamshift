// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    MilestoneRecord, PatchField, TaskClaimDto, TaskRecord, UpdateMilestoneRequest,
    UpdateTaskRequest,
};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::access::{AccessCtx, can_static_project_memo};
use crate::api::{self, ClientApiError};
use crate::board_comments::TaskCommentSection;
use crate::board_dependencies::MilestoneDependencySection;
use crate::board_drafts::{MilestoneDraftSection, TaskDraftSection};
use crate::board_evidence::TaskEvidenceSection;
use crate::board_fields::{SaveState, SyncedText, TextRule, run_save_with_effects};
use crate::board_form::{
    BODY, DescriptionField, FieldSaves, HEADER, HEADER_KIND, MilestonePicker, StatusPicker,
    TextSource, TitleField, TrackPicker,
};
use crate::board_relations::TaskRelationSection;
use crate::board_requests::TaskRequestSection;
use crate::board_snippets::TaskQuoteSection;
use crate::board_state::{
    BoardCtx, StatusIcon, UNTITLED_MILESTONE_LABEL, UNTITLED_TASK_LABEL,
    can_transition_top_level_status, find_milestone, find_task, milestone_task_count,
};
use crate::board_subtasks::SubtaskSection;
use crate::board_task_type::{TaskTypeBadge, TaskTypePicker};
use crate::draft_sync::{BoardTaskDraftField, DraftSyncController, DraftSyncTarget};
use crate::icons::{IconArrowUpRight, IconCheck, IconClose, IconFlag, IconLock, IconTrash};
use crate::sessions::use_minute_clock;
use crate::sidepane::{SidepaneCtx, SidepaneTab, TabSyncHooks};
use crate::styles::{BTN, BTN_DANGER, DOT_LIVE, DOT_OFF, RimTone};
use crate::url_state::BoardItem;

#[component]
fn MissingItem(ctx: BoardCtx, item: BoardItem) -> impl IntoView {
    let loaded = Memo::new(move |_| ctx.snapshot.with(Option::is_some));
    let (kind, absent) = match item {
        BoardItem::Task(_) => ("Task", "Task not found."),
        BoardItem::Milestone(_) => ("Milestone", "Milestone not found."),
    };
    view! {
        <header class=HEADER>
            <span class=HEADER_KIND>{kind}</span>
        </header>
        <div class=BODY>
            <p class="text-[13.5px] text-text-muted">
                {move || if loaded.get() { absent } else { "Loading…" }}
            </p>
        </div>
    }
}

#[derive(Clone, Copy)]
struct DeleteFlow {
    confirming: RwSignal<bool>,
    deleting: RwSignal<bool>,
    error: RwSignal<Option<ClientApiError>>,
}

impl DeleteFlow {
    fn new() -> Self {
        Self {
            confirming: RwSignal::new(false),
            deleting: RwSignal::new(false),
            error: RwSignal::new(None),
        }
    }

    fn run(
        self,
        sidepane: SidepaneCtx,
        tab: SidepaneTab,
        deleted_label: String,
        on_deleted: impl FnOnce() + 'static,
        request: impl Future<Output = Result<(), ClientApiError>> + 'static,
    ) {
        if self.deleting.get_untracked() {
            return;
        }
        sidepane.cancel_tab_pending(&tab);
        self.deleting.set(true);
        self.error.set(None);
        spawn_local(async move {
            match request.await {
                Ok(()) => {
                    on_deleted();
                    sidepane.close_tab_after_delete(&tab);
                    sidepane
                        .show_toast
                        .run((format!("Deleted {deleted_label}"), false));
                }
                Err(err) if !self.deleting.is_disposed() => {
                    self.deleting.set(false);
                    self.error.set(Some(err));
                    sidepane.resume_tab_pending(&tab);
                }
                Err(err) => sidepane.show_toast.run((err.to_string(), true)),
            }
        });
    }
}

fn register_edit_pane_lifecycle(
    sidepane: SidepaneCtx,
    tab: &SidepaneTab,
    title: SyncedText,
    description: SyncedText,
    saves: FieldSaves,
    delete: DeleteFlow,
) {
    let hooks = TabSyncHooks {
        flush: Callback::new(move |()| {
            title.commit();
            description.commit();
        }),
        cancel_pending: Callback::new(move |()| {
            title.cancel_pending();
            description.cancel_pending();
        }),
        resume_pending: Callback::new(move |()| {
            title.resume_pending();
            description.resume_pending();
        }),
    };
    sidepane.register_tab_hooks(tab.clone(), hooks);

    let cleanup_tab = tab.clone();
    on_cleanup(move || {
        sidepane.unregister_tab_hooks(&cleanup_tab);
        sidepane.set_tab_saving(&cleanup_tab, false);
        sidepane.set_live_title(&cleanup_tab, None);
    });

    let sync_tab = tab.clone();
    let saving_sync = Effect::new(move |_| {
        sidepane.set_tab_saving(&sync_tab, saves.any_saving());
    });
    on_cleanup(move || saving_sync.stop());

    let confirm_tab = tab.clone();
    let reset_confirm = Effect::new(move |_| {
        if !sidepane.is_tab_visible(&confirm_tab) && delete.confirming.get_untracked() {
            delete.confirming.set(false);
            delete.error.set(None);
        }
    });
    on_cleanup(move || reset_confirm.stop());
}

fn build_title_live_callbacks(
    sidepane: SidepaneCtx,
    tab: &SidepaneTab,
    title: SyncedText,
) -> (Callback<String>, Callback<()>) {
    let input_tab = tab.clone();
    let on_input = Callback::new(move |value: String| {
        sidepane.promote_tab(&input_tab);
        if title.matches_server_idle(&value) {
            sidepane.set_live_title(&input_tab, None);
        } else {
            sidepane.set_live_title(&input_tab, Some(value));
        }
    });
    let revert_tab = tab.clone();
    let on_revert = Callback::new(move |()| {
        sidepane.set_live_title(&revert_tab, None);
    });
    (on_input, on_revert)
}

#[component]
fn HeaderSaveStatus(saves: FieldSaves) -> impl IntoView {
    let status = Memo::new(move |_| saves.aggregate_status());
    view! {
        <span
            class="ml-auto inline-flex items-center justify-end gap-1 min-w-[58px] text-[11.8px] font-[520] text-text-muted whitespace-nowrap"
            aria-live="polite"
        >
            {move || match status.get() {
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
                SaveState::Failed(_) => view! {
                    <span class="text-danger-text">"Save failed"</span>
                }
                .into_any(),
                SaveState::Idle => ().into_any(),
            }}
        </span>
    }
}

#[component]
fn DeleteButton(flow: DeleteFlow, label: Signal<String>) -> impl IntoView {
    view! {
        <button
            type="button"
            class=move || {
                let confirming = if flow.confirming.get() { " is-confirming" } else { "" };
                format!("bs-ghost-danger !w-[30px] !h-[30px] !p-0 !rounded-[8px] grid place-items-center max-md:!w-10 max-md:!h-10{confirming}")
            }
            aria-label=move || label.get()
            aria-expanded=move || if flow.confirming.get() { "true" } else { "false" }
            title=move || label.get()
            on:click=move |_| flow.confirming.update(|open| *open = !*open)
        >
            <IconTrash class="!w-3.5 !h-3.5" />
        </button>
    }
}

#[component]
fn DeleteConfirmBar(
    flow: DeleteFlow,
    message: Signal<String>,
    confirm_label: &'static str,
    keep_label: &'static str,
    on_confirm: Callback<()>,
) -> impl IntoView {
    view! {
        <Show when=move || flow.confirming.get()>
            <div class="flex-none flex flex-col gap-2.5 px-4 py-3 bg-danger-bg border-b border-danger-ring" role="alert">
                <p class="text-[12.8px] font-[560] text-text-strong">{move || message.get()}</p>
                {move || flow.error.get().map(|err| view! {
                    <p class="text-[12.5px] text-danger-text">{err.to_string()}</p>
                })}
                <div class="flex items-center justify-end gap-2">
                    <button
                        type="button"
                        class=format!("{BTN} !min-h-7 !px-2.5 !text-[12.2px] max-md:!min-h-10")
                        disabled=move || flow.deleting.get()
                        on:click=move |_| flow.confirming.set(false)
                    >
                        {keep_label}
                    </button>
                    <button
                        type="button"
                        class=format!("{BTN_DANGER} !min-h-7 !px-2.5 !text-[12.2px] max-md:!min-h-10")
                        disabled=move || flow.deleting.get()
                        on:click=move |_| on_confirm.run(())
                    >
                        {move || if flow.deleting.get() { "Deleting…" } else { confirm_label }}
                    </button>
                </div>
            </div>
        </Show>
    }
}

#[component]
pub fn EditTaskPane(
    sidepane: SidepaneCtx,
    ctx: BoardCtx,
    tab: SidepaneTab,
    id: i64,
) -> impl IntoView {
    let task = Memo::new(move |_| {
        ctx.snapshot.with(|current| {
            current
                .as_ref()
                .and_then(|snapshot| find_task(snapshot, id).cloned())
        })
    });
    let exists = Memo::new(move |_| task.with(Option::is_some));

    view! {
        <Show
            when=move || exists.get()
            fallback=move || view! { <MissingItem ctx=ctx item=BoardItem::Task(id) /> }
        >
            <EditTaskFields sidepane=sidepane ctx=ctx tab=tab.clone() id=id task=task />
        </Show>
    }
}

fn read_task<T>(
    task: Memo<Option<TaskRecord>>,
    field: impl Fn(&TaskRecord) -> T + Send + Sync + 'static,
) -> Signal<T>
where
    T: Default + Clone + Send + Sync + 'static,
{
    Signal::derive(move || task.with(|current| current.as_ref().map(&field).unwrap_or_default()))
}

#[component]
fn ActiveTaskClaimCard(
    ctx: BoardCtx,
    active: TaskClaimDto,
    can_write: Memo<bool>,
    releasing: RwSignal<bool>,
    release_error: RwSignal<Option<String>>,
    on_release: Callback<()>,
) -> impl IntoView {
    let TaskClaimDto {
        isolation_mode,
        canonical_path,
        owner_label,
        owner_conversation_id,
        owner_tab_id,
        owner_alive,
        ..
    } = active;
    let tone = if owner_alive {
        RimTone::Running
    } else {
        RimTone::Warn
    };
    let dot_class = if owner_alive { DOT_LIVE } else { DOT_OFF };
    let status_pill_class = if owner_alive {
        "bg-live-bg text-done"
    } else {
        "bg-warn-bg text-warn"
    };
    let status_label = if owner_alive { "Live" } else { "Stopped" };
    let can_jump = owner_conversation_id.is_some() || owner_tab_id.is_some();
    let mode_label = isolation_mode.display_label();
    let owner_jump_label = owner_label.clone();

    view! {
        <section
            class="bs-rim-card px-3 py-2.5 flex flex-col gap-2"
            data-tone=tone.as_data_tone()
            on:pointermove=move |event| crate::dom_events::update_rim_pointer(&event)
            aria-label="Task claim"
        >
            <div class="flex items-center justify-between gap-2 min-w-0">
                <span class="inline-flex items-center gap-1.5 text-[12px] font-semibold text-text-muted">
                    <IconLock class="!w-3.5 !h-3.5" />
                    <span>"Task claim"</span>
                </span>
                <span class=format!("inline-flex items-center gap-1.5 h-5 px-2 rounded-full text-[11px] font-semibold {status_pill_class}")>
                    <span class=dot_class aria-hidden="true"></span>
                    <span>{status_label}</span>
                </span>
            </div>
            <div class="flex items-center justify-between gap-2 min-w-0 flex-wrap">
                {if can_jump {
                    let jump_tab = owner_tab_id.clone();
                    view! {
                        <button
                            type="button"
                            class=format!("{BTN} !min-h-7 !px-2.5 !text-[12.2px] !gap-1.5 max-w-full")
                            title=format!("Open {owner_jump_label}")
                            on:click=move |_| {
                                ctx.open_claim_session(owner_conversation_id, jump_tab.clone());
                            }
                        >
                            <span class="truncate">{owner_label}</span>
                            <IconArrowUpRight class="!w-3.5 !h-3.5 flex-none" />
                        </button>
                    }
                    .into_any()
                } else {
                    view! {
                        <span class="text-[13px] font-semibold text-text-strong truncate">{owner_label}</span>
                    }
                    .into_any()
                }}
                <Show when=move || can_write.get()>
                    <button
                        type="button"
                        class="bs-ghost-danger inline-flex items-center gap-1 h-7 px-2 rounded-[7px] text-[12px] font-medium cursor-pointer disabled:opacity-45"
                        disabled=move || releasing.get()
                        on:click=move |_| on_release.run(())
                    >
                        <IconClose class="!w-3 h-3" />
                        <span>{move || if releasing.get() { "Releasing…" } else { "Force release" }}</span>
                    </button>
                </Show>
            </div>
            <div class="flex items-center gap-1.5 min-w-0 text-[11.8px] text-text-muted">
                <span class="font-mono flex-none">{mode_label}</span>
                {canonical_path.map(|path| {
                    let path_title = path.clone();
                    view! {
                        <span class="text-text-faint flex-none" aria-hidden="true">"·"</span>
                        <span class="font-mono text-text-faint truncate min-w-0" title=path_title>
                            {path}
                        </span>
                    }
                })}
            </div>
            {move || release_error.get().map(|msg| view! {
                <p class="text-[12px] text-danger-text">{msg}</p>
            })}
        </section>
    }
}

#[component]
fn TaskClaimCard(
    sidepane: SidepaneCtx,
    ctx: BoardCtx,
    project_id: String,
    task_id: i64,
    task: Memo<Option<TaskRecord>>,
    can_write: Memo<bool>,
) -> impl IntoView {
    let claim =
        Memo::new(move |_| task.with(|current| current.as_ref().and_then(|t| t.claim.clone())));
    let claimed_subtasks = Memo::new(move |_| {
        task.with(|current| {
            current.as_ref().map_or(0, |t| {
                t.subtasks.iter().filter(|sub| sub.claim.is_some()).count()
            })
        })
    });
    let releasing = RwSignal::new(false);
    let release_error = RwSignal::new(None::<String>);
    let on_release = Callback::new(move |()| {
        if releasing.get_untracked() {
            return;
        }
        let pid = project_id.clone();
        releasing.set(true);
        release_error.set(None);
        spawn_local(async move {
            match api::force_release_task_claim(task_id).await {
                Ok(()) => {
                    sidepane.board_cache.clear_task_claim(&pid, task_id);
                    if !releasing.is_disposed() {
                        releasing.set(false);
                    }
                    sidepane
                        .show_toast
                        .run((String::from("Released task claim"), false));
                }
                Err(err) if !releasing.is_disposed() => {
                    releasing.set(false);
                    release_error.set(Some(err.to_string()));
                }
                Err(err) => sidepane.show_toast.run((err.to_string(), true)),
            }
        });
    });

    view! {
        {move || {
            if let Some(active) = claim.get() {
                view! {
                    <ActiveTaskClaimCard
                        ctx=ctx
                        active=active
                        can_write=can_write
                        releasing=releasing
                        release_error=release_error
                        on_release=on_release
                    />
                }
                .into_any()
            } else {
                let sub_count = claimed_subtasks.get();
                if sub_count > 0 {
                    let noun = if sub_count == 1 { "sub-task" } else { "sub-tasks" };
                    view! {
                        <p class="text-[12px] text-text-muted">
                            {format!("Claimed at sub-task level ({sub_count} active {noun}).")}
                        </p>
                    }
                    .into_any()
                } else {
                    ().into_any()
                }
            }
        }}
    }
}

#[component]
fn EditTaskFields(
    sidepane: SidepaneCtx,
    ctx: BoardCtx,
    tab: SidepaneTab,
    id: i64,
    task: Memo<Option<TaskRecord>>,
) -> impl IntoView {
    let saves = FieldSaves::new();
    let delete = DeleteFlow::new();
    let suffix = tab.dom_id_suffix();
    let project_id = tab.project_id().to_owned();
    let can_write = can_static_project_memo(project_id.clone(), AccessCtx::can_project_board_write);
    let can_decide =
        can_static_project_memo(project_id.clone(), AccessCtx::can_project_board_decide);
    let read_only = Signal::derive(move || !can_write.get());

    let patch = {
        let project_id = project_id.clone();
        let tab = tab.clone();
        move |state: RwSignal<SaveState>, request: UpdateTaskRequest| {
            sidepane.promote_tab(&tab);
            let pid = project_id.clone();
            let err_tab = tab.clone();
            run_save_with_effects(
                state,
                move |record: TaskRecord| sidepane.board_cache.upsert_task(&pid, record),
                move |err| sidepane.notify_background_save_error(&err_tab, &err),
                async move { api::update_task(id, &request).await },
            );
        }
    };

    let key = read_task(task, |task| task.key.clone());
    let task_type = read_task(task, |task| task.task_type);
    let status = read_task(task, |task| task.status);
    let track = read_task(task, |task| task.track);
    let milestone_id = read_task(task, |task| task.milestone_id);
    let now_secs = use_minute_clock();
    let title_draft_target = {
        let pid = project_id.clone();
        Memo::new(move |_| {
            can_write.get().then(|| {
                DraftSyncTarget::for_board_task_field(&pid, id, BoardTaskDraftField::Title)
            })
        })
    };
    let desc_draft_target = {
        let pid = project_id.clone();
        Memo::new(move |_| {
            can_write.get().then(|| {
                DraftSyncTarget::for_board_task_field(&pid, id, BoardTaskDraftField::Description)
            })
        })
    };
    let title_draft_sync = DraftSyncController::new(title_draft_target);
    let desc_draft_sync = DraftSyncController::new(desc_draft_target);

    let title = {
        let pid = project_id.clone();
        let drained_tab = tab.clone();
        let err_tab = tab.clone();
        SyncedText::new(
            read_task(task, |task| task.title.clone()),
            TextRule::OptionalTitle,
            saves.title,
            move |text| {
                let pid = pid.clone();
                async move {
                    let record = api::update_task(
                        id,
                        &UpdateTaskRequest {
                            title: Some(text),
                            ..UpdateTaskRequest::default()
                        },
                    )
                    .await?;
                    sidepane.board_cache.upsert_task(&pid, record);
                    Ok(())
                }
            },
        )
        .with_on_drained(move || {
            sidepane.set_live_title(&drained_tab, None);
            title_draft_sync.clear_now(true);
        })
        .with_on_error(move |err| sidepane.notify_background_save_error(&err_tab, &err))
    };

    let description = {
        let pid = project_id.clone();
        let err_tab = tab.clone();
        SyncedText::new(
            read_task(task, |task| task.description.clone()),
            TextRule::FreeText,
            saves.description,
            move |text| {
                let pid = pid.clone();
                async move {
                    let record = api::update_task(
                        id,
                        &UpdateTaskRequest {
                            description: Some(text),
                            ..UpdateTaskRequest::default()
                        },
                    )
                    .await?;
                    sidepane.board_cache.upsert_task(&pid, record);
                    Ok(())
                }
            },
        )
        .with_on_drained(move || desc_draft_sync.clear_now(true))
        .with_on_error(move |err| sidepane.notify_background_save_error(&err_tab, &err))
    };

    title_draft_sync.set_on_remote(move |update| {
        if !can_write.get_untracked() {
            return;
        }
        let Some(remote) = update else {
            return;
        };
        let task_updated_at = task.with_untracked(|cur| cur.as_ref().map_or(0, |t| t.updated_at));
        let saved_title =
            task.with_untracked(|cur| cur.as_ref().map_or_else(String::new, |t| t.title.clone()));
        if should_hydrate_board_field_draft(
            remote.updated_at,
            task_updated_at,
            &remote.snapshot.body,
            &saved_title,
        ) {
            title.hydrate_draft(remote.snapshot.body);
        }
    });

    desc_draft_sync.set_on_remote(move |update| {
        if !can_write.get_untracked() {
            return;
        }
        let Some(remote) = update else {
            return;
        };
        let task_updated_at = task.with_untracked(|cur| cur.as_ref().map_or(0, |t| t.updated_at));
        let saved_desc = task.with_untracked(|cur| {
            cur.as_ref()
                .map_or_else(String::new, |t| t.description.clone())
        });
        if should_hydrate_board_field_draft(
            remote.updated_at,
            task_updated_at,
            &remote.snapshot.body,
            &saved_desc,
        ) {
            description.hydrate_draft(remote.snapshot.body);
        }
    });

    register_edit_pane_lifecycle(sidepane, &tab, title, description, saves, delete);
    let (base_title_input, base_title_revert) = build_title_live_callbacks(sidepane, &tab, title);
    let on_title_input = Callback::new(move |value: String| {
        base_title_input.run(value.clone());
        title_draft_sync.set_body(value);
    });
    let on_title_revert = Callback::new(move |()| {
        base_title_revert.run(());
        title_draft_sync.clear_now(true);
    });
    let title_synced_override = Signal::derive(move || {
        let draft_synced = title_draft_sync.synced_body().get();
        if draft_synced.is_empty() {
            title.synced_value()
        } else {
            draft_synced
        }
    });
    let desc_synced_override = Signal::derive(move || {
        let draft_synced = desc_draft_sync.synced_body().get();
        if draft_synced.is_empty() {
            description.synced_value()
        } else {
            draft_synced
        }
    });

    let lane_label = Memo::new(move |_| {
        milestone_id.get().map_or_else(
            || String::from("Unassigned"),
            |milestone| {
                ctx.snapshot.with(|current| {
                    current
                        .as_ref()
                        .and_then(|snapshot| find_milestone(snapshot, milestone))
                        .map_or_else(String::new, |record| format!("in {}", record.key))
                })
            },
        )
    });
    let delete_message = Signal::derive(move || {
        let subtasks = task.with(|current| current.as_ref().map_or(0, |task| task.subtasks.len()));
        match subtasks {
            0 => format!("Delete {} permanently?", key.get()),
            1 => format!("Delete {} and its sub-task?", key.get()),
            count => format!("Delete {} and {count} sub-tasks?", key.get()),
        }
    });

    let auto_focus = {
        let tab = tab.clone();
        Callback::new(move |()| sidepane.consume_auto_focus(&tab))
    };
    let on_confirm_delete = {
        let tab = tab.clone();
        let project_id = project_id.clone();
        Callback::new(move |()| {
            let pid = project_id.clone();
            delete.run(
                sidepane,
                tab.clone(),
                key.get_untracked(),
                move || sidepane.board_cache.remove_task(&pid, id),
                api::delete_task(id),
            );
        })
    };

    let patch_type = patch.clone();
    let patch_status = patch.clone();
    let patch_track = patch.clone();
    let patch_milestone = patch;

    view! {
        <header class=HEADER>
            <span class=HEADER_KIND>
                {move || view! { <StatusIcon status=status.get() /> }}
                <span class="font-mono font-semibold text-text-strong">{move || key.get()}</span>
                {move || view! { <TaskTypeBadge task_type=task_type.get() collapsible=false /> }}
                <span class="overflow-hidden text-ellipsis">{move || lane_label.get()}</span>
            </span>
            <HeaderSaveStatus saves=saves />
            <Show when=move || can_write.get()>
                <DeleteButton flow=delete label=Signal::derive(move || format!("Delete task {}", key.get())) />
            </Show>
        </header>
        <Show when=move || can_write.get()>
            <DeleteConfirmBar
                flow=delete
                message=delete_message
                confirm_label="Delete"
                keep_label="Keep"
                on_confirm=on_confirm_delete
            />
        </Show>
        <div class=BODY>
            <TitleField
                source=TextSource::Synced(title)
                save=saves.title
                placeholder=UNTITLED_TASK_LABEL
                synced_override=title_synced_override
                on_input_change=on_title_input
                on_revert=on_title_revert
                auto_focus=auto_focus
                read_only=read_only
            />
            <div class="flex flex-col gap-3">
                <TaskTypePicker
                    current=task_type
                    on_pick=Callback::new(move |next| {
                        if task_type.get_untracked() != next {
                            patch_type(saves.task_type, UpdateTaskRequest { task_type: Some(next), ..UpdateTaskRequest::default() });
                        }
                    })
                    save=saves.task_type
                    label_id=format!("board-inspector-type-{suffix}")
                    read_only=read_only
                />
                <StatusPicker
                    current=status
                    on_pick=Callback::new(move |next| {
                        let prev = status.get_untracked();
                        if prev != next
                            && can_transition_top_level_status(
                                prev,
                                next,
                                can_write.get_untracked(),
                                can_decide.get_untracked(),
                            )
                        {
                            patch_status(saves.status, UpdateTaskRequest { status: Some(next), ..UpdateTaskRequest::default() });
                        }
                    })
                    save=saves.status
                    label_id=format!("board-inspector-status-{suffix}")
                    read_only=read_only
                    can_decide=Signal::from(can_decide)
                />
                <TrackPicker
                    current=track
                    on_pick=Callback::new(move |next| {
                        if track.get_untracked() != next {
                            patch_track(saves.track, UpdateTaskRequest { track: Some(next), ..UpdateTaskRequest::default() });
                        }
                    })
                    save=saves.track
                    label_id=format!("board-inspector-track-{suffix}")
                    read_only=read_only
                />
                <MilestonePicker
                    ctx=ctx
                    current=milestone_id
                    on_pick=Callback::new(move |next: Option<i64>| {
                        if milestone_id.get_untracked() != next {
                            let change = next.map_or(PatchField::Clear, PatchField::Set);
                            patch_milestone(saves.milestone, UpdateTaskRequest { milestone_id: change, ..UpdateTaskRequest::default() });
                        }
                    })
                    save=saves.milestone
                    label_id=format!("board-inspector-milestone-{suffix}")
                    read_only=read_only
                />
            </div>
            <TaskClaimCard
                sidepane=sidepane
                ctx=ctx
                project_id=project_id.clone()
                task_id=id
                task=task
                can_write=can_write
            />
            <div class="flex flex-col gap-[20px]">
                <TaskRequestSection ctx=ctx task_id=id now_secs=now_secs />
                <div class="order-2">
                    <DescriptionField
                        source=TextSource::Synced(description)
                        save=saves.description
                        placeholder="Add task notes (Markdown)…"
                        synced_override=desc_synced_override
                        input_id=format!("board-inspector-description-{suffix}")
                        on_input_change=Callback::new(move |value: String| {
                            ctx.mark_edited();
                            desc_draft_sync.set_body(value);
                        })
                        on_revert=Callback::new(move |()| {
                            desc_draft_sync.clear_now(true);
                        })
                        read_only=read_only
                    />
                </div>
            </div>
            <SubtaskSection ctx=ctx parent_id=id task=task />
            <TaskEvidenceSection ctx=ctx task_id=id />
            <TaskCommentSection ctx=ctx task_id=id track=track now_secs=now_secs />
            <TaskQuoteSection ctx=ctx task=task />
            <TaskDraftSection ctx=ctx task=task />
            <TaskRelationSection ctx=ctx task_id=id />
        </div>
    }
}

#[component]
pub fn EditMilestonePane(
    sidepane: SidepaneCtx,
    ctx: BoardCtx,
    tab: SidepaneTab,
    id: i64,
) -> impl IntoView {
    let milestone = Memo::new(move |_| {
        ctx.snapshot.with(|current| {
            current
                .as_ref()
                .and_then(|snapshot| find_milestone(snapshot, id).cloned())
        })
    });
    let exists = Memo::new(move |_| milestone.with(Option::is_some));

    view! {
        <Show
            when=move || exists.get()
            fallback=move || view! { <MissingItem ctx=ctx item=BoardItem::Milestone(id) /> }
        >
            <EditMilestoneFields sidepane=sidepane ctx=ctx tab=tab.clone() id=id milestone=milestone />
        </Show>
    }
}

fn read_milestone<T>(
    milestone: Memo<Option<MilestoneRecord>>,
    field: impl Fn(&MilestoneRecord) -> T + Send + Sync + 'static,
) -> Signal<T>
where
    T: Default + Clone + Send + Sync + 'static,
{
    Signal::derive(move || {
        milestone.with(|current| current.as_ref().map(&field).unwrap_or_default())
    })
}

#[component]
fn EditMilestoneFields(
    sidepane: SidepaneCtx,
    ctx: BoardCtx,
    tab: SidepaneTab,
    id: i64,
    milestone: Memo<Option<MilestoneRecord>>,
) -> impl IntoView {
    let saves = FieldSaves::new();
    let delete = DeleteFlow::new();
    let suffix = tab.dom_id_suffix();
    let project_id = tab.project_id().to_owned();
    let can_write = can_static_project_memo(project_id.clone(), AccessCtx::can_project_board_write);
    let read_only = Signal::derive(move || !can_write.get());

    let key = read_milestone(milestone, |milestone| milestone.key.clone());
    let title = {
        let pid = project_id.clone();
        let drained_tab = tab.clone();
        let err_tab = tab.clone();
        SyncedText::new(
            read_milestone(milestone, |milestone| milestone.title.clone()),
            TextRule::RequiredTitle,
            saves.title,
            move |text| {
                let pid = pid.clone();
                async move {
                    let record = api::update_milestone(
                        id,
                        &UpdateMilestoneRequest {
                            title: Some(text),
                            description: None,
                        },
                    )
                    .await?;
                    sidepane.board_cache.upsert_milestone(&pid, record);
                    Ok(())
                }
            },
        )
        .with_on_drained(move || sidepane.set_live_title(&drained_tab, None))
        .with_on_error(move |err| sidepane.notify_background_save_error(&err_tab, &err))
    };

    let description = {
        let pid = project_id.clone();
        let err_tab = tab.clone();
        SyncedText::new(
            read_milestone(milestone, |milestone| milestone.description.clone()),
            TextRule::FreeText,
            saves.description,
            move |text| {
                let pid = pid.clone();
                async move {
                    let record = api::update_milestone(
                        id,
                        &UpdateMilestoneRequest {
                            title: None,
                            description: Some(text),
                        },
                    )
                    .await?;
                    sidepane.board_cache.upsert_milestone(&pid, record);
                    Ok(())
                }
            },
        )
        .with_on_error(move |err| sidepane.notify_background_save_error(&err_tab, &err))
    };

    register_edit_pane_lifecycle(sidepane, &tab, title, description, saves, delete);
    let (on_title_input, on_title_revert) = build_title_live_callbacks(sidepane, &tab, title);

    let delete_message = Signal::derive(move || {
        let tasks = ctx.snapshot.with(|current| {
            current
                .as_ref()
                .map_or(0, |snapshot| milestone_task_count(snapshot, id))
        });
        match tasks {
            0 => format!("Delete {} permanently?", key.get()),
            1 => format!("Delete {}? 1 task moves to Unassigned.", key.get()),
            count => format!("Delete {}? {count} tasks move to Unassigned.", key.get()),
        }
    });

    let on_confirm_delete = Callback::new(move |()| {
        let pid = project_id.clone();
        delete.run(
            sidepane,
            tab.clone(),
            key.get_untracked(),
            move || sidepane.board_cache.remove_milestone(&pid, id),
            api::delete_milestone(id),
        );
    });

    view! {
        <header class=HEADER>
            <span class=HEADER_KIND>
                <IconFlag class="!w-3.5 !h-3.5" />
                <span class="font-mono font-semibold text-text-strong">{move || key.get()}</span>
                <span>"Milestone"</span>
            </span>
            <HeaderSaveStatus saves=saves />
            <Show when=move || can_write.get()>
                <DeleteButton flow=delete label=Signal::derive(move || format!("Delete milestone {}", key.get())) />
            </Show>
        </header>
        <Show when=move || can_write.get()>
            <DeleteConfirmBar
                flow=delete
                message=delete_message
                confirm_label="Delete"
                keep_label="Keep"
                on_confirm=on_confirm_delete
            />
        </Show>
        <div class=BODY>
            <TitleField
                source=TextSource::Synced(title)
                save=saves.title
                placeholder=UNTITLED_MILESTONE_LABEL
                on_input_change=on_title_input
                on_revert=on_title_revert
                read_only=read_only
            />
            <DescriptionField
                source=TextSource::Synced(description)
                save=saves.description
                placeholder="Add milestone notes (Markdown)…"
                input_id=format!("board-inspector-description-{suffix}")
                on_input_change=Callback::new(move |_value: String| ctx.mark_edited())
                read_only=read_only
            />
            <MilestoneDraftSection ctx=ctx milestone_id=id />
            <MilestoneDependencySection ctx=ctx milestone_id=id />
        </div>
    }
}

#[must_use]
pub fn should_hydrate_board_field_draft(
    remote_updated_at: i64,
    entity_updated_at: i64,
    remote_text: &str,
    saved_text: &str,
) -> bool {
    !remote_text.is_empty() && remote_updated_at >= entity_updated_at && remote_text != saved_text
}

#[cfg(test)]
mod tests {
    use super::should_hydrate_board_field_draft;
    use crate::draft_sync::{BoardTaskDraftField, DraftSyncTarget};

    #[test]
    fn board_task_inspector_hydration_never_overwrites_newer_server_description() {
        assert!(!should_hydrate_board_field_draft(
            1_000,
            2_000,
            "older remote draft",
            "newer saved description",
        ));
        assert!(should_hydrate_board_field_draft(
            2_500,
            2_000,
            "newer unsaved draft",
            "older saved description",
        ));
        assert!(!should_hydrate_board_field_draft(
            2_500,
            2_000,
            "same text",
            "same text",
        ));
        assert!(!should_hydrate_board_field_draft(
            2_500,
            2_000,
            "",
            "saved description",
        ));
    }

    #[test]
    fn board_task_title_and_description_draft_targets_are_isolated() {
        let title = DraftSyncTarget::for_board_task_field("p1", 42, BoardTaskDraftField::Title);
        let desc =
            DraftSyncTarget::for_board_task_field("p1", 42, BoardTaskDraftField::Description);
        let milestone_new = DraftSyncTarget::for_board_milestone("p1", None);
        assert_eq!(title.target_id, "task:42:title");
        assert_eq!(desc.target_id, "task:42:description");
        assert_eq!(milestone_new.target_id, "milestone:new");
        assert_ne!(title, desc);
        assert_ne!(title, milestone_new);
    }
}
