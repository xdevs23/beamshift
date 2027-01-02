// SPDX-License-Identifier: AGPL-3.0-only

mod creator;

use beamshift_contracts::{
    ClaimJumpTargetWire, ClaimLivenessWire, MilestoneRecord, PatchField, ProjectSessionMutexDto,
    ProjectSessionMutexModeWire, StartTaskSessionRequest, TaskCheckoutDto, TaskClaimDto,
    TaskRecord, TaskStatusWire, TaskTrackWire, UpdateMilestoneRequest, UpdateTaskRequest,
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
use crate::icons::{
    IconAlertCircle, IconArrowUpRight, IconBot, IconCheck, IconClose, IconFlag, IconGitBranch,
    IconLock, IconPlay, IconRotateCcw, IconTrash,
};
use crate::sessions::use_minute_clock;
use crate::sidepane::{SidepaneCtx, SidepaneTab, TabSyncHooks};
use crate::spinner::Spinner;
use crate::styles::{BTN, BTN_DANGER, BTN_PRIMARY, DOT_LIVE, DOT_OFF, RimTone};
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

const GHOST_DANGER_BASE: &str = "text-text-muted bg-transparent cursor-pointer transition-[background-color,color,box-shadow,opacity] duration-150 motion-reduce:transition-none hover:text-danger-text hover:bg-danger-bg hover:shadow-[inset_0_0_0_1px_var(--danger-ring)] focus-visible:text-danger-text focus-visible:bg-danger-bg focus-visible:shadow-[inset_0_0_0_1px_var(--danger-ring)] focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 disabled:opacity-45 disabled:cursor-default disabled:pointer-events-none [@media(hover:none)]:text-danger-text [@media(hover:none)]:opacity-100 [@media(pointer:coarse)]:text-danger-text [@media(pointer:coarse)]:opacity-100";

const GHOST_DANGER_ACTION: &str = "inline-flex items-center gap-1 h-7 px-2 rounded-[7px] text-[12px] font-medium text-text-muted bg-transparent cursor-pointer transition-[background-color,color,box-shadow,opacity] duration-150 motion-reduce:transition-none hover:text-danger-text hover:bg-danger-bg hover:shadow-[inset_0_0_0_1px_var(--danger-ring)] focus-visible:text-danger-text focus-visible:bg-danger-bg focus-visible:shadow-[inset_0_0_0_1px_var(--danger-ring)] focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 disabled:opacity-45 disabled:cursor-default disabled:pointer-events-none [@media(hover:none)]:min-h-[30px] [@media(hover:none)]:px-2.5 [@media(hover:none)]:text-danger-text [@media(hover:none)]:opacity-100 [@media(pointer:coarse)]:min-h-[30px] [@media(pointer:coarse)]:px-2.5 [@media(pointer:coarse)]:text-danger-text [@media(pointer:coarse)]:opacity-100";

#[component]
fn DeleteButton(flow: DeleteFlow, label: Signal<String>) -> impl IntoView {
    view! {
        <button
            type="button"
            class=move || {
                let state = if flow.confirming.get() {
                    "text-danger-text bg-danger-bg font-semibold shadow-[inset_0_0_0_1px_var(--danger-ring)] cursor-pointer transition-[background-color,color,box-shadow,opacity] duration-150 motion-reduce:transition-none focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 disabled:opacity-45 disabled:cursor-default disabled:pointer-events-none"
                } else {
                    GHOST_DANGER_BASE
                };
                format!("w-[30px] h-[30px] p-0 rounded-[8px] grid place-items-center max-md:w-10 max-md:h-10 {state}")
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TaskMutexBlock {
    ManualActive(Vec<String>),
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TaskAgentSessionState {
    RunningClaim {
        claim: TaskClaimDto,
        checkout: Option<TaskCheckoutDto>,
    },
    UnknownClaim {
        claim: TaskClaimDto,
        checkout: Option<TaskCheckoutDto>,
    },
    PreservedCheckout {
        checkout: TaskCheckoutDto,
        dead_claim: Option<TaskClaimDto>,
        can_resume: bool,
        mutex_block: Option<TaskMutexBlock>,
        claimed_subtasks: usize,
    },
    ReadyToStart {
        dead_claim: Option<TaskClaimDto>,
        mutex_block: Option<TaskMutexBlock>,
        claimed_subtasks: usize,
    },
    GitRequired {
        dead_claim: Option<TaskClaimDto>,
        claimed_subtasks: usize,
    },
    NotLaunchable {
        dead_claim: Option<TaskClaimDto>,
        status: TaskStatusWire,
        track: TaskTrackWire,
        claimed_subtasks: usize,
    },
}

pub(crate) fn derive_task_agent_session_state(
    task: &TaskRecord,
    project_git_backed: bool,
    session_mutex: &ProjectSessionMutexDto,
) -> TaskAgentSessionState {
    let claimed_subtasks = task
        .subtasks
        .iter()
        .filter(|sub| sub.claim.is_some())
        .count();
    let mutex_block = match session_mutex.mode {
        ProjectSessionMutexModeWire::ManualActive => Some(TaskMutexBlock::ManualActive(
            session_mutex.blocking_labels.clone(),
        )),
        ProjectSessionMutexModeWire::Unknown => Some(TaskMutexBlock::Unavailable),
        ProjectSessionMutexModeWire::Idle | ProjectSessionMutexModeWire::ManagedActive => None,
    };

    if let Some(claim) = task.claim.clone() {
        if claim.liveness == ClaimLivenessWire::Alive || claim.owner_alive {
            return TaskAgentSessionState::RunningClaim {
                claim,
                checkout: task.checkout.clone(),
            };
        }
        if claim.liveness == ClaimLivenessWire::Unknown {
            return TaskAgentSessionState::UnknownClaim {
                claim,
                checkout: task.checkout.clone(),
            };
        }
    }

    let dead_claim = task.claim.clone();
    let is_manual_launchable = task.track == TaskTrackWire::Manual
        && !task.paused_by_parent
        && matches!(
            task.status,
            TaskStatusWire::Ready | TaskStatusWire::InProgress
        );

    if let Some(checkout) = task.checkout.clone() {
        return TaskAgentSessionState::PreservedCheckout {
            checkout,
            dead_claim,
            can_resume: project_git_backed && is_manual_launchable,
            mutex_block,
            claimed_subtasks,
        };
    }

    if !is_manual_launchable {
        return TaskAgentSessionState::NotLaunchable {
            dead_claim,
            status: task.status,
            track: task.track,
            claimed_subtasks,
        };
    }

    if !project_git_backed {
        return TaskAgentSessionState::GitRequired {
            dead_claim,
            claimed_subtasks,
        };
    }

    TaskAgentSessionState::ReadyToStart {
        dead_claim,
        mutex_block,
        claimed_subtasks,
    }
}

fn format_open_claim_label(claim: &TaskClaimDto) -> String {
    match &claim.jump_target {
        Some(ClaimJumpTargetWire::SessionChat { conversation_id }) => {
            format!("Open Session #{conversation_id}")
        }
        _ => format!("Open {}", claim.owner_label),
    }
}

fn format_mutex_blocked_notice(block: &TaskMutexBlock) -> String {
    match block {
        TaskMutexBlock::ManualActive(blockers) if blockers.is_empty() => {
            String::from("Blocked while a manual checkout session is active. Close it first.")
        }
        TaskMutexBlock::ManualActive(blockers) => format!(
            "Blocked while manual checkout is active ({}). Close it first.",
            blockers.join(", ")
        ),
        TaskMutexBlock::Unavailable => String::from(
            "Session status is unavailable right now. Launching is temporarily locked.",
        ),
    }
}

fn format_claimed_subtasks_notice(claimed_subtasks: usize, action: &str) -> String {
    let noun = if claimed_subtasks == 1 {
        "sub-task"
    } else {
        "sub-tasks"
    };
    format!("Finish or release {claimed_subtasks} claimed {noun} before {action} this task.")
}

fn format_task_launch_lock_tooltip(
    claimed_subtasks: usize,
    mutex_block: Option<&TaskMutexBlock>,
    action: &str,
) -> Option<String> {
    let mut parts = Vec::new();
    if claimed_subtasks > 0 {
        parts.push(format_claimed_subtasks_notice(claimed_subtasks, action));
    }
    if let Some(block) = mutex_block {
        parts.push(format_mutex_blocked_notice(block));
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PruneBusyAction {
    Keep,
    Delete,
    ForceDelete,
}

#[component]
fn AgentSessionForTaskCard(
    sidepane: SidepaneCtx,
    ctx: BoardCtx,
    project_id: String,
    task_id: i64,
    task: Memo<Option<TaskRecord>>,
    can_write: Memo<bool>,
    can_start_session: Memo<bool>,
    can_prune_checkout: Memo<bool>,
) -> impl IntoView {
    let view_state = Memo::new(move |_| {
        let git_backed = ctx.project_git_backed.get();
        let mutex = ctx.session_mutex();
        task.with(|current| {
            current
                .as_ref()
                .map(|record| derive_task_agent_session_state(record, git_backed, &mutex))
        })
    });

    let starting = RwSignal::new(false);
    let pruning_action = RwSignal::new(Option::<PruneBusyAction>::None);
    let prune_confirm_open = RwSignal::new(false);
    let prune_confirm_force = RwSignal::new(false);
    let prune_confirm_ref = NodeRef::<leptos::html::Div>::new();
    let releasing = RwSignal::new(false);
    let action_error = RwSignal::new(None::<String>);

    let focus_prune = Effect::new(move |prev: Option<bool>| {
        let open = prune_confirm_open.get() || prune_confirm_force.get();
        if open && !prev.unwrap_or(false) {
            request_animation_frame(move || {
                if let Some(el) = prune_confirm_ref.try_get_untracked().flatten() {
                    drop(el.focus());
                }
            });
        }
        open
    });
    on_cleanup(move || focus_prune.stop());

    let pid_start = project_id.clone();
    let on_start_or_resume = Callback::new(move |()| {
        if starting.get_untracked() || pruning_action.with_untracked(Option::is_some) {
            return;
        }
        let pid = pid_start.clone();
        starting.set(true);
        action_error.set(None);
        spawn_local(async move {
            match api::start_or_resume_task_session(
                &pid,
                task_id,
                &StartTaskSessionRequest::default(),
            )
            .await
            {
                Ok(resp) => {
                    let conv_id = resp.conversation.id;
                    let resumed = resp.resumed;
                    sidepane.board_cache.apply_task_session_started(
                        &pid,
                        task_id,
                        &resp.claim,
                        &resp.checkout,
                    );
                    if !starting.is_disposed() {
                        starting.set(false);
                    }
                    let toast = if resumed {
                        format!("Resumed checkout in Session #{conv_id}")
                    } else {
                        format!("Started Session #{conv_id}")
                    };
                    sidepane.show_toast.run((toast, false));
                    ctx.open_claim_session(ClaimJumpTargetWire::SessionChat {
                        conversation_id: conv_id,
                    });
                }
                Err(err) if !starting.is_disposed() => {
                    starting.set(false);
                    action_error.set(Some(err.to_string()));
                }
                Err(err) => sidepane.show_toast.run((err.to_string(), true)),
            }
        });
    });

    let pid_prune = project_id.clone();
    let on_prune = Callback::new(move |(delete_files, force): (bool, bool)| {
        if pruning_action.with_untracked(Option::is_some) || starting.get_untracked() {
            return;
        }
        let pid = pid_prune.clone();
        let busy_kind = match (delete_files, force) {
            (false, _) => PruneBusyAction::Keep,
            (true, false) => PruneBusyAction::Delete,
            (true, true) => PruneBusyAction::ForceDelete,
        };
        pruning_action.set(Some(busy_kind));
        action_error.set(None);
        spawn_local(async move {
            match api::prune_task_checkout(&pid, task_id, delete_files, force).await {
                Ok(()) => {
                    sidepane.board_cache.clear_task_checkout(&pid, task_id);
                    if !pruning_action.is_disposed() {
                        pruning_action.set(None);
                        prune_confirm_open.set(false);
                        prune_confirm_force.set(false);
                    }
                    let msg = if delete_files {
                        String::from("Deleted task checkout files")
                    } else {
                        String::from("Unlinked task checkout. Files kept on disk.")
                    };
                    sidepane.show_toast.run((msg, false));
                }
                Err(err) if !pruning_action.is_disposed() => {
                    pruning_action.set(None);
                    if delete_files && !force && err.is_server_code(409, "worktree_dirty") {
                        prune_confirm_force.set(true);
                    }
                    action_error.set(Some(err.to_string()));
                }
                Err(err) => sidepane.show_toast.run((err.to_string(), true)),
            }
        });
    });

    let pid_release = project_id;
    let on_release = Callback::new(move |()| {
        if releasing.get_untracked() {
            return;
        }
        let pid = pid_release.clone();
        releasing.set(true);
        action_error.set(None);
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
                    action_error.set(Some(err.to_string()));
                }
                Err(err) => sidepane.show_toast.run((err.to_string(), true)),
            }
        });
    });

    view! {
        {move || {
            let state = view_state.get()?;
            match state {
                TaskAgentSessionState::RunningClaim { claim, checkout } => {
                    let known_jump = claim
                        .jump_target
                        .clone()
                        .filter(|target| !matches!(target, ClaimJumpTargetWire::Unknown));
                    let open_label = format_open_claim_label(&claim);
                    let owner_label = claim.owner_label.clone();
                    let mode_label = claim.isolation_mode.display_label();
                    let branch_label = checkout.as_ref().map(|co| co.branch.clone());
                    let path_label = checkout
                        .as_ref()
                        .map(|co| co.path.clone())
                        .or(claim.canonical_path);
                    Some(
                        view! {
                            <section
                                class="bs-rim-card px-3 py-2.5 flex flex-col gap-2"
                                data-tone=RimTone::Running.as_data_tone()
                                on:pointermove=move |event| crate::dom_events::update_rim_pointer(&event)
                                aria-label="Agent session for task"
                            >
                                <div class="flex items-center justify-between gap-2 min-w-0">
                                    <span class="inline-flex items-center gap-1.5 text-[12px] font-semibold text-text-muted">
                                        <IconBot class="!w-3.5 !h-3.5" />
                                        <span>"Agent session for task"</span>
                                    </span>
                                    <span class="inline-flex items-center gap-1.5 h-5 px-2 rounded-full text-[11px] font-semibold bg-live-bg text-done">
                                        <span class=DOT_LIVE aria-hidden="true"></span>
                                        <span>"Live"</span>
                                    </span>
                                </div>
                                <div class="flex items-center justify-between gap-2 min-w-0 flex-wrap">
                                    {if let Some(target) = known_jump {
                                        let open_title = open_label.clone();
                                        view! {
                                            <button
                                                type="button"
                                                class=format!("{BTN_PRIMARY} !min-h-7 !px-2.5 !text-[12.2px] !gap-1.5 max-w-full")
                                                title=open_title
                                                on:click=move |_| ctx.open_claim_session(target.clone())
                                            >
                                                <span class="truncate">{open_label}</span>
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
                                            class=GHOST_DANGER_ACTION
                                            disabled=move || releasing.get()
                                            on:click=move |_| on_release.run(())
                                        >
                                            <IconClose class="!w-3 !h-3" />
                                            <span>{move || if releasing.get() { "Releasing…" } else { "Force release" }}</span>
                                        </button>
                                    </Show>
                                </div>
                                <div class="flex items-center gap-1.5 min-w-0 text-[11.8px] text-text-muted flex-wrap">
                                    {if let Some(branch) = branch_label {
                                        view! {
                                            <span class="inline-flex items-center gap-1 font-mono text-text flex-none">
                                                <IconGitBranch class="!w-3 !h-3 flex-none" />
                                                <span>{branch}</span>
                                            </span>
                                        }
                                        .into_any()
                                    } else {
                                        view! {
                                            <span class="font-mono flex-none">{mode_label}</span>
                                        }
                                        .into_any()
                                    }}
                                    {path_label.map(|path| {
                                        let path_title = path.clone();
                                        view! {
                                            <span class="text-text-faint flex-none" aria-hidden="true">"·"</span>
                                            <span class="font-mono text-text-faint truncate min-w-0" title=path_title>
                                                {path}
                                            </span>
                                        }
                                    })}
                                </div>
                                {move || action_error.get().map(|msg| view! {
                                    <p class="text-[12px] text-danger-text">{msg}</p>
                                })}
                            </section>
                        }
                        .into_any(),
                    )
                }
                TaskAgentSessionState::UnknownClaim { claim, checkout } => {
                    let owner = claim.owner_label.clone();
                    let open_label = format_open_claim_label(&claim);
                    let jump = claim
                        .jump_target
                        .filter(|target| !matches!(target, ClaimJumpTargetWire::Unknown));
                    let branch = checkout.as_ref().map(|c| c.branch.clone());
                    let path = checkout
                        .as_ref()
                        .map(|c| c.path.clone())
                        .or(claim.canonical_path);
                    Some(
                        view! {
                            <section
                                class="bs-rim-card px-3 py-2.5 flex flex-col gap-2"
                                data-tone=RimTone::Warn.as_data_tone()
                                on:pointermove=move |event| crate::dom_events::update_rim_pointer(&event)
                                aria-label="Agent session for task"
                            >
                                <div class="flex items-center justify-between gap-2 min-w-0">
                                    <span class="inline-flex items-center gap-1.5 text-[12px] font-semibold text-text-muted">
                                        <IconBot class="!w-3.5 !h-3.5" />
                                        <span>"Agent session for task"</span>
                                    </span>
                                    <span class="inline-flex items-center gap-1.5 h-5 px-2 rounded-full text-[11px] font-semibold bg-warn-bg text-warn">
                                        <IconAlertCircle class="!w-3 !h-3" />
                                        <span>"Session status unavailable"</span>
                                    </span>
                                </div>
                                <p class="text-[12px] text-text-muted">
                                    {format!("Session status unavailable for {owner}. Wait until session liveness recovers before taking over.")}
                                </p>
                                {(branch.is_some() || path.is_some()).then(|| {
                                    let path_title = path.clone().unwrap_or_default();
                                    view! {
                                        <div class="flex items-center gap-1.5 min-w-0 text-[11.8px] text-text-muted flex-wrap">
                                            {branch.map(|b| view! {
                                                <span class="inline-flex items-center gap-1 font-mono text-text flex-none">
                                                    <IconGitBranch class="!w-3 !h-3 flex-none" />
                                                    <span>{b}</span>
                                                </span>
                                            })}
                                            {path.map(|p| view! {
                                                <span class="font-mono text-text-faint truncate min-w-0" title=path_title>
                                                    {p}
                                                </span>
                                            })}
                                        </div>
                                    }
                                })}
                                <div class="flex items-center gap-1.5 flex-wrap">
                                    {jump.map(|target| {
                                        let label = open_label.clone();
                                        view! {
                                            <button
                                                type="button"
                                                class=format!("{BTN} !min-h-7 !px-2.5 !text-[12.2px] !gap-1.5")
                                                on:click=move |_| ctx.open_claim_session(target.clone())
                                            >
                                                <span>{label}</span>
                                                <IconArrowUpRight class="!w-3.5 !h-3.5 flex-none" />
                                            </button>
                                        }
                                    })}
                                    <Show when=move || can_write.get()>
                                        <button
                                            type="button"
                                            class=GHOST_DANGER_ACTION
                                            disabled=move || releasing.get()
                                            on:click=move |_| on_release.run(())
                                        >
                                            <IconClose class="!w-3 !h-3" />
                                            <span>{move || if releasing.get() { "Releasing…" } else { "Force release" }}</span>
                                        </button>
                                    </Show>
                                </div>
                                {move || action_error.get().map(|msg| view! {
                                    <p class="text-[12px] text-danger-text">{msg}</p>
                                })}
                            </section>
                        }
                        .into_any(),
                    )
                }
                TaskAgentSessionState::PreservedCheckout {
                    checkout,
                    dead_claim,
                    can_resume,
                    mutex_block,
                    claimed_subtasks,
                } => {
                    let blocked = mutex_block.is_some() || claimed_subtasks > 0;
                    let lock_tooltip = format_task_launch_lock_tooltip(
                        claimed_subtasks,
                        mutex_block.as_ref(),
                        "resuming",
                    );
                    let branch = checkout.branch.clone();
                    let path = checkout.path.clone();
                    let path_title = path.clone();
                    let is_dirty = checkout.dirty;
                    let has_dead_claim = dead_claim.is_some();
                    let prior_label = dead_claim.as_ref().map(|c| c.owner_label.clone());
                    let busy = move || {
                        starting.get() || pruning_action.with(Option::is_some) || releasing.get()
                    };
                    Some(
                        view! {
                            <section
                                class="bs-rim-card px-3 py-2.5 flex flex-col gap-2"
                                data-tone=RimTone::Warn.as_data_tone()
                                on:pointermove=move |event| crate::dom_events::update_rim_pointer(&event)
                                aria-label="Agent session for task"
                            >
                                <div class="flex items-center justify-between gap-2 min-w-0">
                                    <span class="inline-flex items-center gap-1.5 text-[12px] font-semibold text-text-muted">
                                        <IconBot class="!w-3.5 !h-3.5" />
                                        <span>"Agent session for task"</span>
                                    </span>
                                    <span class="inline-flex items-center gap-1.5 h-5 px-2 rounded-full text-[11px] font-semibold bg-warn-bg text-warn">
                                        <span class=DOT_OFF aria-hidden="true"></span>
                                        <span>"Stopped"</span>
                                    </span>
                                </div>
                                {prior_label.map(|owner| view! {
                                    <p class="text-[12px] text-text-muted">
                                        {format!("Previous session ({owner}) stopped with checkout preserved.")}
                                    </p>
                                })}
                                <div class="flex items-center gap-1.5 min-w-0 text-[11.8px] text-text-muted flex-wrap">
                                    <span class="inline-flex items-center gap-1 font-mono text-text flex-none">
                                        <IconGitBranch class="!w-3 !h-3 flex-none" />
                                        <span>{branch}</span>
                                    </span>
                                    {is_dirty.then(|| view! {
                                        <span class="text-warn font-medium flex-none">"· uncommitted changes"</span>
                                    })}
                                    <span class="text-text-faint flex-none" aria-hidden="true">"·"</span>
                                    <span class="font-mono text-text-faint truncate min-w-0" title=path_title>
                                        {path}
                                    </span>
                                </div>
                                <div class="flex items-center gap-1.5 flex-wrap">
                                    <Show when=move || can_resume && can_start_session.get()>
                                        <button
                                            type="button"
                                            class=format!("{BTN_PRIMARY} !min-h-7 !px-2.5 !text-[12.2px] !gap-1.5 disabled:!cursor-not-allowed")
                                            title=lock_tooltip.clone()
                                            disabled=move || blocked || busy()
                                            on:click=move |_| on_start_or_resume.run(())
                                        >
                                            <Show
                                                when=move || starting.get()
                                                fallback=|| view! { <IconRotateCcw class="!w-3.5 !h-3.5 flex-none" /> }
                                            >
                                                <Spinner class="!w-3.5 !h-3.5 flex-none" />
                                            </Show>
                                            <span>{move || if starting.get() { "Resuming…" } else { "Take over & resume checkout" }}</span>
                                        </button>
                                    </Show>
                                    <Show when=move || can_prune_checkout.get()>
                                        {move || {
                                            if prune_confirm_force.get() {
                                                view! {
                                                    <div
                                                        node_ref=prune_confirm_ref
                                                        tabindex="-1"
                                                        role="group"
                                                        aria-label="Confirm force delete checkout"
                                                        class="inline-flex flex-wrap items-center gap-1.5 focus:outline-none focus-visible:outline-2 focus-visible:outline-focus"
                                                        on:keydown=move |event: leptos::ev::KeyboardEvent| {
                                                            if event.key() == "Escape"
                                                                && pruning_action.with_untracked(Option::is_none)
                                                            {
                                                                event.stop_propagation();
                                                                event.prevent_default();
                                                                prune_confirm_force.set(false);
                                                                prune_confirm_open.set(false);
                                                                action_error.set(None);
                                                            }
                                                        }
                                                    >
                                                        <button
                                                            type="button"
                                                            class=format!("{BTN_DANGER} !min-h-7 max-md:!min-h-11 [@media(pointer:coarse)]:!min-h-11 !px-2.5 !text-[12px] !gap-1")
                                                            disabled=busy
                                                            on:click=move |_| on_prune.run((true, true))
                                                        >
                                                            <IconTrash class="!w-3 !h-3 flex-none" />
                                                            <span>{move || if pruning_action.get() == Some(PruneBusyAction::ForceDelete) { "Deleting…" } else { "Force delete files" }}</span>
                                                        </button>
                                                        <button
                                                            type="button"
                                                            class=format!("{BTN} !min-h-7 max-md:!min-h-11 [@media(pointer:coarse)]:!min-h-11 !px-2.5 !text-[12px]")
                                                            disabled=busy
                                                            on:click=move |_| on_prune.run((false, false))
                                                        >
                                                            <span>{move || if pruning_action.get() == Some(PruneBusyAction::Keep) { "Unlinking…" } else { "Unlink (keep files)" }}</span>
                                                        </button>
                                                        <button
                                                            type="button"
                                                            class=format!("{BTN} !min-h-7 max-md:!min-h-11 [@media(pointer:coarse)]:!min-h-11 !px-2.5 !text-[12px]")
                                                            disabled=busy
                                                            on:click=move |_| {
                                                                prune_confirm_force.set(false);
                                                                prune_confirm_open.set(false);
                                                                action_error.set(None);
                                                            }
                                                        >
                                                            <span>"Cancel"</span>
                                                        </button>
                                                    </div>
                                                }
                                                .into_any()
                                            } else if prune_confirm_open.get() {
                                                view! {
                                                    <div
                                                        node_ref=prune_confirm_ref
                                                        tabindex="-1"
                                                        role="group"
                                                        aria-label="Remove checkout options"
                                                        class="inline-flex flex-wrap items-center gap-1.5 focus:outline-none focus-visible:outline-2 focus-visible:outline-focus"
                                                        on:keydown=move |event: leptos::ev::KeyboardEvent| {
                                                            if event.key() == "Escape"
                                                                && pruning_action.with_untracked(Option::is_none)
                                                            {
                                                                event.stop_propagation();
                                                                event.prevent_default();
                                                                prune_confirm_open.set(false);
                                                                action_error.set(None);
                                                            }
                                                        }
                                                    >
                                                        <button
                                                            type="button"
                                                            class=format!("{BTN} !min-h-7 max-md:!min-h-11 [@media(pointer:coarse)]:!min-h-11 !px-2.5 !text-[12px]")
                                                            disabled=busy
                                                            on:click=move |_| on_prune.run((false, false))
                                                        >
                                                            <span>{move || if pruning_action.get() == Some(PruneBusyAction::Keep) { "Unlinking…" } else { "Unlink (keep files)" }}</span>
                                                        </button>
                                                        <button
                                                            type="button"
                                                            class=format!("{BTN_DANGER} !min-h-7 max-md:!min-h-11 [@media(pointer:coarse)]:!min-h-11 !px-2.5 !text-[12px] !gap-1")
                                                            disabled=busy
                                                            on:click=move |_| on_prune.run((true, false))
                                                        >
                                                            <IconTrash class="!w-3 !h-3 flex-none" />
                                                            <span>{move || if pruning_action.get() == Some(PruneBusyAction::Delete) { "Deleting…" } else { "Delete files" }}</span>
                                                        </button>
                                                        <button
                                                            type="button"
                                                            class=format!("{BTN} !min-h-7 max-md:!min-h-11 [@media(pointer:coarse)]:!min-h-11 !px-2.5 !text-[12px]")
                                                            disabled=busy
                                                            on:click=move |_| {
                                                                prune_confirm_open.set(false);
                                                                action_error.set(None);
                                                            }
                                                        >
                                                            <span>"Cancel"</span>
                                                        </button>
                                                    </div>
                                                }
                                                .into_any()
                                            } else {
                                                view! {
                                                    <button
                                                        type="button"
                                                        class=format!("{GHOST_DANGER_ACTION} [@media(pointer:coarse)]:!min-h-11")
                                                        disabled=busy
                                                        on:click=move |_| {
                                                            action_error.set(None);
                                                            prune_confirm_open.set(true);
                                                        }
                                                    >
                                                        <IconTrash class="!w-3 !h-3 flex-none" />
                                                        <span>"Remove checkout"</span>
                                                    </button>
                                                }
                                                .into_any()
                                            }
                                        }}
                                    </Show>
                                    <Show when=move || has_dead_claim && can_write.get()>
                                        <button
                                            type="button"
                                            class=GHOST_DANGER_ACTION
                                            disabled=busy
                                            on:click=move |_| on_release.run(())
                                        >
                                            <IconClose class="!w-3 !h-3" />
                                            <span>{move || if releasing.get() { "Releasing…" } else { "Force release" }}</span>
                                        </button>
                                    </Show>
                                </div>
                                {move || action_error.get().map(|msg| view! {
                                    <p class="text-[12px] text-danger-text">{msg}</p>
                                })}
                            </section>
                        }
                        .into_any(),
                    )
                }
                TaskAgentSessionState::ReadyToStart {
                    dead_claim,
                    mutex_block,
                    claimed_subtasks,
                } => {
                    let blocked = mutex_block.is_some() || claimed_subtasks > 0;
                    let lock_tooltip = format_task_launch_lock_tooltip(
                        claimed_subtasks,
                        mutex_block.as_ref(),
                        "starting",
                    );
                    let has_dead_claim = dead_claim.is_some();
                    let dead_owner = dead_claim.as_ref().map(|c| c.owner_label.clone());
                    let busy = move || starting.get() || releasing.get();
                    Some(
                        view! {
                            <section
                                class="bs-rim-card px-3 py-2.5 flex flex-col gap-2"
                                data-tone=if has_dead_claim {
                                    RimTone::Warn.as_data_tone()
                                } else {
                                    RimTone::Neutral.as_data_tone()
                                }
                                on:pointermove=move |event| crate::dom_events::update_rim_pointer(&event)
                                aria-label="Agent session for task"
                            >
                                <div class="flex items-center justify-between gap-2 min-w-0">
                                    <span class="inline-flex items-center gap-1.5 text-[12px] font-semibold text-text-muted">
                                        <IconBot class="!w-3.5 !h-3.5" />
                                        <span>"Agent session for task"</span>
                                    </span>
                                    {dead_owner.map(|owner| view! {
                                        <span class="inline-flex items-center gap-1.5 h-5 px-2 rounded-full text-[11px] font-semibold bg-warn-bg text-warn">
                                            <span class=DOT_OFF aria-hidden="true"></span>
                                            <span>{format!("{owner} stopped")}</span>
                                        </span>
                                    })}
                                </div>
                                <div class="flex items-center gap-2 flex-wrap">
                                    <Show when=move || can_start_session.get()>
                                        <button
                                            type="button"
                                            class=format!("{BTN_PRIMARY} !min-h-7 !px-2.5 !text-[12.2px] !gap-1.5 disabled:!cursor-not-allowed")
                                            title=lock_tooltip.clone()
                                            disabled=move || blocked || busy()
                                            on:click=move |_| on_start_or_resume.run(())
                                        >
                                            <Show
                                                when=move || starting.get()
                                                fallback=|| view! { <IconPlay class="!w-3.5 !h-3.5 flex-none" /> }
                                            >
                                                <Spinner class="!w-3.5 !h-3.5 flex-none" />
                                            </Show>
                                            <span>{move || if starting.get() { "Starting…" } else { "Start task" }}</span>
                                        </button>
                                    </Show>
                                    <Show when=move || has_dead_claim && can_write.get()>
                                        <button
                                            type="button"
                                            class=GHOST_DANGER_ACTION
                                            disabled=busy
                                            on:click=move |_| on_release.run(())
                                        >
                                            <IconClose class="!w-3 !h-3" />
                                            <span>{move || if releasing.get() { "Releasing…" } else { "Force release" }}</span>
                                        </button>
                                    </Show>
                                </div>
                                <p class="text-[11.8px] text-text-muted">
                                    "Provisions an isolated task checkout and claims this task automatically."
                                </p>
                                {move || action_error.get().map(|msg| view! {
                                    <p class="text-[12px] text-danger-text">{msg}</p>
                                })}
                            </section>
                        }
                        .into_any(),
                    )
                }
                TaskAgentSessionState::GitRequired {
                    dead_claim,
                    claimed_subtasks,
                } => {
                    let has_dead_claim = dead_claim.is_some();
                    let dead_owner = dead_claim.map(|c| c.owner_label);
                    Some(
                        view! {
                            <section
                                class="bs-rim-card px-3 py-2.5 flex flex-col gap-1.5"
                                data-tone=if has_dead_claim {
                                    RimTone::Warn.as_data_tone()
                                } else {
                                    RimTone::Neutral.as_data_tone()
                                }
                                on:pointermove=move |event| crate::dom_events::update_rim_pointer(&event)
                                aria-label="Agent session for task"
                            >
                                <div class="flex items-center justify-between gap-2 min-w-0">
                                    <span class="inline-flex items-center gap-1.5 text-[12px] font-semibold text-text-muted">
                                        <IconBot class="!w-3.5 !h-3.5" />
                                        <span>"Agent session for task"</span>
                                    </span>
                                    {dead_owner.map(|owner| view! {
                                        <span class="inline-flex items-center gap-1.5 h-5 px-2 rounded-full text-[11px] font-semibold bg-warn-bg text-warn">
                                            <span class=DOT_OFF aria-hidden="true"></span>
                                            <span>{format!("{owner} stopped")}</span>
                                        </span>
                                    })}
                                </div>
                                <p class="text-[11.8px] text-text-muted">
                                    "Initialize Git in this local folder to launch isolated task checkouts."
                                </p>
                                {has_dead_claim.then(|| view! {
                                    <Show when=move || can_write.get()>
                                        <div>
                                            <button
                                                type="button"
                                                class=GHOST_DANGER_ACTION
                                                disabled=move || releasing.get()
                                                on:click=move |_| on_release.run(())
                                            >
                                                <IconClose class="!w-3 !h-3" />
                                                <span>{move || if releasing.get() { "Releasing…" } else { "Force release" }}</span>
                                            </button>
                                        </div>
                                    </Show>
                                })}
                                {(claimed_subtasks > 0).then(|| {
                                    let noun = if claimed_subtasks == 1 { "sub-task" } else { "sub-tasks" };
                                    view! {
                                        <p class="text-[11.8px] text-text-muted">
                                            {format!("Claimed at sub-task level ({claimed_subtasks} active {noun}).")}
                                        </p>
                                    }
                                })}
                            </section>
                        }
                        .into_any(),
                    )
                }
                TaskAgentSessionState::NotLaunchable {
                    dead_claim,
                    claimed_subtasks,
                    ..
                } => {
                    if let Some(claim) = dead_claim {
                        let owner_label = claim.owner_label;
                        Some(
                            view! {
                                <section
                                    class="bs-rim-card px-3 py-2.5 flex flex-col gap-2"
                                    data-tone=RimTone::Warn.as_data_tone()
                                    on:pointermove=move |event| crate::dom_events::update_rim_pointer(&event)
                                    aria-label="Agent session for task"
                                >
                                    <div class="flex items-center justify-between gap-2 min-w-0">
                                        <span class="inline-flex items-center gap-1.5 text-[12px] font-semibold text-text-muted">
                                            <IconLock class="!w-3.5 !h-3.5" />
                                            <span>"Agent session for task"</span>
                                        </span>
                                        <span class="inline-flex items-center gap-1.5 h-5 px-2 rounded-full text-[11px] font-semibold bg-warn-bg text-warn">
                                            <span class=DOT_OFF aria-hidden="true"></span>
                                            <span>"Stopped"</span>
                                        </span>
                                    </div>
                                    <div class="flex items-center justify-between gap-2 min-w-0">
                                        <span class="text-[12.5px] font-medium text-text-strong truncate">{owner_label}</span>
                                        <Show when=move || can_write.get()>
                                            <button
                                                type="button"
                                                class=GHOST_DANGER_ACTION
                                                disabled=move || releasing.get()
                                                on:click=move |_| on_release.run(())
                                            >
                                                <IconClose class="!w-3 !h-3" />
                                                <span>{move || if releasing.get() { "Releasing…" } else { "Force release" }}</span>
                                            </button>
                                        </Show>
                                    </div>
                                </section>
                            }
                            .into_any(),
                        )
                    } else if claimed_subtasks > 0 {
                        let noun = if claimed_subtasks == 1 { "sub-task" } else { "sub-tasks" };
                        Some(
                            view! {
                                <p class="text-[12px] text-text-muted">
                                    {format!("Claimed at sub-task level ({claimed_subtasks} active {noun}).")}
                                </p>
                            }
                            .into_any(),
                        )
                    } else {
                        None
                    }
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
    let can_vm_use = can_static_project_memo(project_id.clone(), AccessCtx::can_project_vm_use);
    let can_worktrees_write =
        can_static_project_memo(project_id.clone(), AccessCtx::can_project_worktrees_write);
    let can_start_session =
        Memo::new(move |_| can_write.get() && can_vm_use.get() && can_worktrees_write.get());
    let can_prune_checkout = Memo::new(move |_| can_write.get() && can_worktrees_write.get());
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
    let created_by = read_task(task, |task| task.created_by.clone());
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
                <creator::TaskCreatorRow
                    sidepane=sidepane
                    project_id=project_id.clone()
                    creator=created_by
                />
            </div>
            <AgentSessionForTaskCard
                sidepane=sidepane
                ctx=ctx
                project_id=project_id.clone()
                task_id=id
                task=task
                can_write=can_write
                can_start_session=can_start_session
                can_prune_checkout=can_prune_checkout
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
            <TaskEvidenceSection ctx=ctx sidepane=sidepane task_id=id task=task />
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
    use beamshift_contracts::{
        ClaimIsolationModeWire, ClaimJumpTargetWire, ClaimLivenessWire, ProjectSessionMutexDto,
        ProjectSessionMutexModeWire, TaskCheckoutDto, TaskClaimDto, TaskRecord, TaskStatusWire,
        TaskTrackWire, TaskTypeWire,
    };

    use super::{
        TaskAgentSessionState, TaskMutexBlock, derive_task_agent_session_state,
        format_open_claim_label, should_hydrate_board_field_draft,
    };
    use crate::draft_sync::{BoardTaskDraftField, DraftSyncTarget};

    fn sample_task(status: TaskStatusWire, track: TaskTrackWire) -> TaskRecord {
        TaskRecord {
            id: 42,
            key: String::from("#42"),
            project_id: String::from("p1"),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Task"),
            description: String::new(),
            status,
            stored_status: Some(status),
            paused_by_parent: false,
            track,
            task_type: TaskTypeWire::Feature,
            claim: None,
            checkout: None,
            created_by: None,
            created_at: 1,
            updated_at: 1,
            subtasks: Vec::new(),
        }
    }

    fn sample_claim(liveness: ClaimLivenessWire, conv_id: i64) -> TaskClaimDto {
        TaskClaimDto {
            task_id: 42,
            isolation_mode: ClaimIsolationModeWire::Worktree,
            canonical_path: Some(String::from("/srv/wt/42")),
            owner_subject: format!("coding_conversation:{conv_id}"),
            owner_label: format!("Session #{conv_id}"),
            jump_target: Some(ClaimJumpTargetWire::SessionChat {
                conversation_id: conv_id,
            }),
            owner_alive: liveness == ClaimLivenessWire::Alive,
            liveness,
            claimed_at: 100,
        }
    }

    fn sample_checkout(conv_id: Option<i64>, dirty: bool) -> TaskCheckoutDto {
        TaskCheckoutDto {
            task_id: 42,
            worktree_id: String::from("wt-42"),
            branch: String::from("task/42-demo"),
            path: String::from("/srv/wt/42"),
            conversation_id: conv_id,
            exists: true,
            dirty,
        }
    }

    #[test]
    fn agent_session_state_derives_start_open_resume_mutex_and_nongit() {
        let idle = ProjectSessionMutexDto::default();
        let manual_active = ProjectSessionMutexDto {
            mode: ProjectSessionMutexModeWire::ManualActive,
            blocking_labels: vec![String::from("Terminal #abcd")],
        };
        let unknown_mutex = ProjectSessionMutexDto {
            mode: ProjectSessionMutexModeWire::Unknown,
            blocking_labels: Vec::new(),
        };

        let ready_task = sample_task(TaskStatusWire::Ready, TaskTrackWire::Manual);
        assert_eq!(
            derive_task_agent_session_state(&ready_task, true, &idle),
            TaskAgentSessionState::ReadyToStart {
                dead_claim: None,
                mutex_block: None,
                claimed_subtasks: 0,
            }
        );
        assert_eq!(
            derive_task_agent_session_state(&ready_task, true, &manual_active),
            TaskAgentSessionState::ReadyToStart {
                dead_claim: None,
                mutex_block: Some(TaskMutexBlock::ManualActive(vec![String::from(
                    "Terminal #abcd"
                )])),
                claimed_subtasks: 0,
            }
        );
        assert_eq!(
            derive_task_agent_session_state(&ready_task, true, &unknown_mutex),
            TaskAgentSessionState::ReadyToStart {
                dead_claim: None,
                mutex_block: Some(TaskMutexBlock::Unavailable),
                claimed_subtasks: 0,
            }
        );
        assert_eq!(
            derive_task_agent_session_state(&ready_task, false, &idle),
            TaskAgentSessionState::GitRequired {
                dead_claim: None,
                claimed_subtasks: 0,
            }
        );

        let mut live_task = sample_task(TaskStatusWire::InProgress, TaskTrackWire::Manual);
        let live_claim = sample_claim(ClaimLivenessWire::Alive, 38);
        live_task.claim = Some(live_claim.clone());
        live_task.checkout = Some(sample_checkout(Some(38), false));
        assert_eq!(format_open_claim_label(&live_claim), "Open Session #38");
        assert!(matches!(
            derive_task_agent_session_state(&live_task, true, &idle),
            TaskAgentSessionState::RunningClaim { .. }
        ));

        let mut unknown_claim_task = sample_task(TaskStatusWire::InProgress, TaskTrackWire::Manual);
        unknown_claim_task.claim = Some(sample_claim(ClaimLivenessWire::Unknown, 38));
        unknown_claim_task.checkout = Some(sample_checkout(Some(38), true));
        assert!(matches!(
            derive_task_agent_session_state(&unknown_claim_task, true, &idle),
            TaskAgentSessionState::UnknownClaim { .. }
        ));

        let mut stopped_task = sample_task(TaskStatusWire::InProgress, TaskTrackWire::Manual);
        stopped_task.claim = Some(sample_claim(ClaimLivenessWire::Dead, 38));
        stopped_task.checkout = Some(sample_checkout(Some(38), true));
        assert!(matches!(
            derive_task_agent_session_state(&stopped_task, true, &manual_active),
            TaskAgentSessionState::PreservedCheckout {
                can_resume: true,
                mutex_block: Some(TaskMutexBlock::ManualActive(ref blockers)),
                ..
            } if blockers == &vec![String::from("Terminal #abcd")]
        ));

        let mut done_with_checkout = sample_task(TaskStatusWire::Done, TaskTrackWire::Manual);
        done_with_checkout.checkout = Some(sample_checkout(Some(38), false));
        assert!(matches!(
            derive_task_agent_session_state(&done_with_checkout, true, &idle),
            TaskAgentSessionState::PreservedCheckout {
                can_resume: false,
                ..
            }
        ));

        let orchestrated = sample_task(TaskStatusWire::Ready, TaskTrackWire::Orchestrated);
        assert!(matches!(
            derive_task_agent_session_state(&orchestrated, true, &idle),
            TaskAgentSessionState::NotLaunchable { .. }
        ));
    }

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
