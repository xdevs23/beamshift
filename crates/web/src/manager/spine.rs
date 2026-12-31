// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};

use beamshift_contracts::{
    AttachmentBlockDto, BlockTurnRole, ForkManagerContinuationKind, HarnessId,
    ManagerApprovalDecisionKind, ManagerBlockDto, ManagerBlockPayloadDto, ManagerCompactionReason,
    ManagerRecoveryTargetKind, ManagerRole, ManagerRunStatusDto, ManagerStatusKind,
    ManagerStreamKind, ManagerStreamingTailDto, ManagerSubagentStatus, ManagerTurnRecoveryDto,
    RecoverManagerTurnMode, classify_block_turn_role, is_turn_trigger_payload,
};
use leptos::html::Textarea;
use leptos::prelude::*;
use web_sys::KeyboardEvent;

use super::rich_copy::RichCopyButton;
use crate::attachment_blocks::{AttachmentBlockItem, AttachmentBlockList};
use crate::chat_role::ChatSurfaceRole;
use crate::dom_events::update_rim_pointer;
use crate::harness_consent::HarnessConsentCtx;
use crate::icons::{
    IconAlertCircle, IconArrowRight, IconBell, IconCheck, IconChevronRight, IconClock, IconGitFork,
    IconLayers, IconMessageSquare, IconPencil, IconPlay, IconRefreshCw, IconShield, IconStop,
    IconTerminal,
};
use crate::manager::attachments::conversation_attachments_base_url;
use crate::manager::boot_status::{format_run_detail, format_stage_label};
use crate::manager::chain_summary::CollapsibleTool;
use crate::manager::error_groups::ErrorGroupRow;
use crate::manager::exploration::{
    ActivityChainRow, ExplorationFileScope, StandaloneToolRow, ToolChainRow,
};
use crate::manager::skill_injection::SkillInjectionSpineRow;
use crate::manager::spine_chains::{
    ApprovalOutcome, QuietStep, RawTraceEntry, SpineNode, ThinkingChainRow, ThinkingSpineRow,
    ThinkingStep, group_trace_entries,
};
use crate::manager::subagents::{
    CodeReviewSpineCard, InlineSubagentCard, SubagentSpineContext, extract_spawned_subagent_id,
    find_subagent_by_id, format_subagent_status_label, lens_display_info,
    parse_code_review_tool_seed,
};
use crate::manager::system_notice::SystemNoticeSpineRow;
use crate::manager::time_format::{UtcSecondsFormat, format_timestamp_utc};
use crate::manager::tool_view::{
    ExpandKey, InlineWorkingStatus, MilestoneToolRow, ThinkingStableId, ToolExecution,
    ToolRunStatus, spine_item_class, working_spine_dot_node,
};
use crate::markdown::{
    MarkdownFileScope, render_markdown, render_markdown_preserving_breaks, render_markdown_prose,
};
use crate::shimmer::{ShimmerLine, ShimmerMode, ShimmerSegment};
use crate::spinner::Spinner;
use crate::styles::{BTN, BTN_PRIMARY, POP_SHEET, RimTone};

#[derive(Clone, Copy)]
pub struct SpineUiState {
    pub expanded: RwSignal<HashSet<ExpandKey>>,
    pub editing: RwSignal<Option<(i64, String)>>,
    pub fork_menu_block: RwSignal<Option<i64>>,
}

impl SpineUiState {
    pub fn new() -> Self {
        Self {
            expanded: RwSignal::new(HashSet::new()),
            editing: RwSignal::new(None),
            fork_menu_block: RwSignal::new(None),
        }
    }

    pub fn reset(self) {
        self.expanded.set(HashSet::new());
        self.editing.set(None);
        self.fork_menu_block.set(None);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchIntoDraftRequest {
    pub prev_block_id: Option<i64>,
    pub content: String,
    pub dropped_attachments: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BranchIntoDraftAvailability {
    pub show_option: bool,
    pub drops_attachments: bool,
}

pub(crate) const fn branch_into_draft_availability(
    has_text: bool,
    has_attachments: bool,
) -> BranchIntoDraftAvailability {
    BranchIntoDraftAvailability {
        show_option: has_text,
        drops_attachments: has_text && has_attachments,
    }
}

#[derive(Clone, Copy)]
pub struct SpineCallbacks {
    pub edit_fork: Callback<(Option<i64>, String)>,
    pub rerun_fork: Callback<i64>,
    pub branch_into_draft: Callback<BranchIntoDraftRequest>,
    pub recover_turn: Callback<(i64, RecoverManagerTurnMode)>,
    pub open_task: Callback<i64>,
    pub show_toast: Callback<(String, bool)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ForkMenuOption {
    pub label: &'static str,
    pub description: &'static str,
}

pub(crate) const FORK_RERUN_OPTION: ForkMenuOption = ForkMenuOption {
    label: "Branch & rerun from here",
    description: "Copies history up to here and runs a fresh reply immediately",
};

pub(crate) const FORK_BRANCH_DRAFT_OPTION: ForkMenuOption = ForkMenuOption {
    label: "Branch into draft",
    description: "Opens a new branch with this message in the composer to edit and send",
};

pub(crate) const fn build_rerun_fork_kind(block_id: i64) -> ForkManagerContinuationKind {
    ForkManagerContinuationKind::Rerun {
        up_to_block_id: block_id,
    }
}

pub(crate) const fn build_branch_into_draft_kind(
    prev_block_id: Option<i64>,
) -> ForkManagerContinuationKind {
    ForkManagerContinuationKind::NewThread {
        up_to_block_id: prev_block_id,
        content: None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RecoveryActionState {
    pub target_block_id: i64,
    pub can_resume: bool,
    pub in_flight_mode: Option<RecoverManagerTurnMode>,
}

impl RecoveryActionState {
    pub(crate) const fn is_disabled(self) -> bool {
        self.in_flight_mode.is_some()
    }

    pub(crate) const fn preferred_run_turn_mode(self) -> RecoverManagerTurnMode {
        if self.can_resume {
            RecoverManagerTurnMode::Resume
        } else {
            RecoverManagerTurnMode::Retry
        }
    }
}

#[derive(Clone, Copy)]
struct SpineRecoveryCtx {
    recovery: Option<Memo<Option<ManagerTurnRecoveryDto>>>,
    recovering_mode: Option<Memo<Option<RecoverManagerTurnMode>>>,
    active_working: Memo<bool>,
    on_recover: Callback<(i64, RecoverManagerTurnMode)>,
    read_only: bool,
}

impl SpineRecoveryCtx {
    fn error_action(self, block_id: i64) -> Option<RecoveryActionState> {
        error_recovery_action_state(
            block_id,
            self.recovery.and_then(|signal| signal.get()),
            self.active_working.get(),
            self.recovering_mode.and_then(|signal| signal.get()),
            self.read_only,
        )
    }

    fn unanswered_turn_action(self, block_id: i64) -> Option<RecoveryActionState> {
        unanswered_turn_action_state(
            block_id,
            self.recovery.and_then(|signal| signal.get()),
            self.active_working.get(),
            self.recovering_mode.and_then(|signal| signal.get()),
            self.read_only,
        )
    }

    fn trailing_fallback_action(self, turns: &[TurnItem]) -> Option<RecoveryActionState> {
        trailing_fallback_recovery_action(
            turns,
            self.recovery.and_then(|signal| signal.get()),
            self.active_working.get(),
            self.recovering_mode.and_then(|signal| signal.get()),
            self.read_only,
        )
    }
}

fn error_recovery_action_state(
    block_id: i64,
    recovery: Option<ManagerTurnRecoveryDto>,
    active_working: bool,
    recovering_mode: Option<RecoverManagerTurnMode>,
    read_only: bool,
) -> Option<RecoveryActionState> {
    if read_only || active_working {
        return None;
    }
    let target = recovery?;
    if target.target_block_id != block_id
        || !matches!(
            target.kind,
            ManagerRecoveryTargetKind::TurnError | ManagerRecoveryTargetKind::Interrupted
        )
    {
        return None;
    }
    Some(RecoveryActionState {
        target_block_id: target.target_block_id,
        can_resume: target.can_resume,
        in_flight_mode: recovering_mode,
    })
}

fn unanswered_turn_action_state(
    block_id: i64,
    recovery: Option<ManagerTurnRecoveryDto>,
    active_working: bool,
    recovering_mode: Option<RecoverManagerTurnMode>,
    read_only: bool,
) -> Option<RecoveryActionState> {
    if read_only || active_working {
        return None;
    }
    let target = recovery?;
    if target.target_block_id != block_id
        || target.kind != ManagerRecoveryTargetKind::UnansweredTurn
    {
        return None;
    }
    Some(RecoveryActionState {
        target_block_id: target.target_block_id,
        can_resume: target.can_resume,
        in_flight_mode: recovering_mode,
    })
}

fn trailing_fallback_recovery_action(
    turns: &[TurnItem],
    recovery: Option<ManagerTurnRecoveryDto>,
    active_working: bool,
    recovering_mode: Option<RecoverManagerTurnMode>,
    read_only: bool,
) -> Option<RecoveryActionState> {
    if read_only || active_working {
        return None;
    }
    let target = recovery?;
    if target.kind != ManagerRecoveryTargetKind::UnansweredTurn {
        return None;
    }
    let matched_user_bubble = turns.iter().any(|turn| {
        matches!(
            turn,
            TurnItem::User { block_id, .. } if *block_id == target.target_block_id
        )
    });
    if matched_user_bubble {
        return None;
    }
    Some(RecoveryActionState {
        target_block_id: target.target_block_id,
        can_resume: target.can_resume,
        in_flight_mode: recovering_mode,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TurnItem {
    User {
        key: String,
        block_id: i64,
        prev_block_id: Option<i64>,
        branch_prev_block_id: Option<i64>,
        content: String,
        attachments: Vec<AttachmentBlockDto>,
        has_text: bool,
        queued_from: Option<i64>,
    },
    Assistant {
        key: String,
        segments: Vec<AssistantSegment>,
    },
    ModelSwitch {
        key: String,
        from_harness: Option<HarnessId>,
        from_model: Option<String>,
        to_harness: HarnessId,
        to_model: String,
        compacted: bool,
    },
    Compacted {
        key: String,
        reason: ManagerCompactionReason,
    },
    ScratchFolderRecreated {
        key: String,
        detail: Option<String>,
    },
    ScheduledWake {
        key: String,
        schedule_id: Option<i64>,
        label: Option<String>,
        prompt: String,
        fired_at: i64,
    },
    BoardNotification {
        key: String,
        from_cursor: i64,
        to_cursor: i64,
        event_count: u32,
        markdown: String,
        delivered_at: i64,
    },
    SubagentNotification {
        key: String,
        subagent_id: Option<i64>,
        role: String,
        status: ManagerSubagentStatus,
        summary: String,
        notified_at: i64,
    },
    SlashCommand {
        key: String,
        name: String,
        args: String,
        harness: String,
    },
}

impl TurnItem {
    fn key(&self) -> &str {
        match self {
            Self::User { key, .. }
            | Self::Assistant { key, .. }
            | Self::ModelSwitch { key, .. }
            | Self::Compacted { key, .. }
            | Self::ScratchFolderRecreated { key, .. }
            | Self::ScheduledWake { key, .. }
            | Self::BoardNotification { key, .. }
            | Self::SubagentNotification { key, .. }
            | Self::SlashCommand { key, .. } => key,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AssistantSegment {
    Spine(Vec<SpineNode>),
    Prose { content: String, streaming: bool },
    CommandOutput { content: String, is_error: bool },
}

#[component]
pub fn ManagerThreadView(
    role: ChatSurfaceRole,
    blocks: Memo<Vec<ManagerBlockDto>>,
    streaming_tails: Memo<Vec<ManagerStreamingTailDto>>,
    active_working: Memo<bool>,
    run_status: Memo<Option<ManagerRunStatusDto>>,
    project_id: Memo<String>,
    project_root: Memo<String>,
    worktree_id: Memo<Option<String>>,
    conversation_id: Memo<Option<i64>>,
    ui: SpineUiState,
    callbacks: SpineCallbacks,
    #[prop(optional)] recovery: Option<Memo<Option<ManagerTurnRecoveryDto>>>,
    #[prop(optional)] recovering_mode: Option<Memo<Option<RecoverManagerTurnMode>>>,
    #[prop(optional)] subagents: Option<SubagentSpineContext>,
    #[prop(default = false)] read_only: bool,
) -> impl IntoView {
    let recovery_ctx = SpineRecoveryCtx {
        recovery,
        recovering_mode,
        active_working,
        on_recover: callbacks.recover_turn,
        read_only,
    };
    let attachment_base_url = Memo::new(move |_| {
        let pid = project_id.get();
        let cid = conversation_id.get()?;
        match role {
            ChatSurfaceRole::ScratchSession => {
                Some(conversation_attachments_base_url(role, None, cid))
            }
            ChatSurfaceRole::Manager | ChatSurfaceRole::CodingSession => {
                (!pid.is_empty()).then(|| conversation_attachments_base_url(role, Some(&pid), cid))
            }
        }
    });
    let turns = Memo::new(move |_| {
        let running = active_working.get();
        blocks.with(|block_list| {
            streaming_tails.with(|tails| build_turns_with_running(block_list, tails, running))
        })
    });
    let turn_keys = Memo::new(move |_| {
        turns.with(|list| list.iter().map(|t| t.key().to_owned()).collect::<Vec<_>>())
    });
    let show_standalone_working = Memo::new(move |_| {
        turns.with(|list| show_standalone_working_row(list, active_working.get()))
    });
    let container_cls = if read_only {
        "w-full px-3.5 py-3 flex flex-col gap-5 min-w-0"
    } else {
        "w-[min(780px,calc(100%-48px))] max-sm:w-[calc(100%-24px)] mx-auto pt-4 pb-8 flex flex-col gap-7 max-sm:gap-5 min-w-0"
    };

    view! {
        <div class=container_cls data-thread-turns="">
            <For each=move || turn_keys.get() key=|key| key.clone() let:turn_key>
                <KeyedTurnSlot
                    role=role
                    turn_key=turn_key
                    turns=turns
                    active_working=active_working
                    run_status=run_status
                    project_id=project_id
                    project_root=project_root
                    worktree_id=worktree_id
                    conversation_id=conversation_id
                    attachment_base_url=attachment_base_url
                    ui=ui
                    callbacks=callbacks
                    recovery_ctx=recovery_ctx
                    subagents=subagents
                    read_only=read_only
                />
            </For>
            <Show when=move || show_standalone_working.get()>
                <div class="min-w-0">
                    <WorkingSpineRow run_status=run_status />
                </div>
            </Show>
            <TrailingFallbackRecoveryRow turns=turns recovery_ctx=recovery_ctx />
        </div>
    }
}

#[component]
fn TrailingFallbackRecoveryRow(
    turns: Memo<Vec<TurnItem>>,
    recovery_ctx: SpineRecoveryCtx,
) -> impl IntoView {
    let fallback_action =
        Memo::new(move |_| turns.with(|list| recovery_ctx.trailing_fallback_action(list)));

    view! {
        {move || {
            fallback_action.get().map(|action| {
                let mode = action.preferred_run_turn_mode();
                let target_block_id = action.target_block_id;
                let disabled = action.is_disabled();
                let spinning = action.in_flight_mode.is_some();
                view! {
                    <div class="w-full flex items-center justify-end gap-2 min-w-0">
                        <span class="text-[12px] text-text-muted">
                            "Pending turn not started"
                        </span>
                        <button
                            type="button"
                            disabled=disabled
                            title="Run the pending turn"
                            class="h-7 px-2.5 rounded-[8px] inline-flex items-center gap-1.5 text-[12px] font-medium bg-surface text-text-strong shadow-[inset_0_0_0_1px_var(--border-strong)] hover:bg-hover cursor-pointer disabled:opacity-55 disabled:cursor-default transition-colors"
                            on:click=move |event| {
                                event.stop_propagation();
                                recovery_ctx.on_recover.run((target_block_id, mode));
                            }
                        >
                            {if spinning {
                                view! { <Spinner class="!w-3 !h-3 flex-none" /> }.into_any()
                            } else {
                                view! { <IconPlay class="!w-3 h-3 flex-none" /> }.into_any()
                            }}
                            <span>"Run turn"</span>
                        </button>
                    </div>
                }
            })
        }}
    }
}

fn resolve_harness_name(consent: Option<HarnessConsentCtx>, id: &HarnessId) -> String {
    consent.map_or_else(|| id.as_str().to_owned(), |ctx| ctx.display_name(id))
}

fn resolve_working_status<F>(
    run_status: Option<&ManagerRunStatusDto>,
    harness_name: F,
) -> InlineWorkingStatus
where
    F: Fn(&HarnessId) -> String,
{
    let label = format_stage_label(run_status, &harness_name);
    let detail = format_run_detail(run_status, &harness_name);
    let progress_bps = run_status.and_then(|item| item.progress_bps);
    InlineWorkingStatus {
        label,
        detail,
        progress_bps,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveWorkingPlacement {
    None,
    TrailingQuietNode,
    WorkingRow,
}

fn show_standalone_working_row(turns: &[TurnItem], active_working: bool) -> bool {
    active_working && !matches!(turns.last(), Some(TurnItem::Assistant { .. }))
}

fn trailing_quiet_split(
    segments: &[AssistantSegment],
) -> Option<(&[AssistantSegment], &[SpineNode])> {
    let (AssistantSegment::Spine(nodes), earlier_segments) = segments.split_last()? else {
        return None;
    };
    let (_, earlier_nodes) = nodes.split_last().filter(|(last, _)| last.is_quiet())?;
    Some((earlier_segments, earlier_nodes))
}

fn assistant_working_placement(
    turn: &TurnItem,
    is_last_turn: bool,
    active_working: bool,
) -> ActiveWorkingPlacement {
    if !active_working || !is_last_turn {
        return ActiveWorkingPlacement::None;
    }
    let TurnItem::Assistant { segments, .. } = turn else {
        return ActiveWorkingPlacement::None;
    };
    if let Some((earlier_segments, earlier_nodes)) = trailing_quiet_split(segments) {
        let earlier_active = earlier_segments.iter().any(segment_has_active_indicator)
            || earlier_nodes.iter().any(spine_node_has_active_indicator);
        if earlier_active {
            ActiveWorkingPlacement::None
        } else {
            ActiveWorkingPlacement::TrailingQuietNode
        }
    } else if segments.iter().any(segment_has_active_indicator) {
        ActiveWorkingPlacement::None
    } else {
        ActiveWorkingPlacement::WorkingRow
    }
}

#[component]
fn WorkingSpineRow(run_status: Memo<Option<ManagerRunStatusDto>>) -> impl IntoView {
    let consent = use_context::<HarnessConsentCtx>();
    let progress_bps = Memo::new(move |_| {
        run_status.with(|status| status.as_ref().and_then(|item| item.progress_bps))
    });
    let label = Memo::new(move |_| {
        run_status.with(|status| {
            format_stage_label(status.as_ref(), |id| resolve_harness_name(consent, id))
        })
    });
    let detail = Memo::new(move |_| {
        run_status.with(|status| {
            format_run_detail(status.as_ref(), |id| resolve_harness_name(consent, id))
        })
    });
    let shimmer_segments = Memo::new(move |_| {
        vec![ShimmerSegment::new(
            label.get(),
            "text-[13.5px] font-medium",
            "text-text",
        )]
    });

    view! {
        <div class=spine_item_class(false)>
            {working_spine_dot_node(progress_bps, label)}
            <div class="min-h-[34px] px-2 pl-1.5 py-1.5 flex flex-col justify-center gap-0.5 min-w-0">
                <ShimmerLine
                    segments=shimmer_segments
                    mode=ShimmerMode::Calm
                    container_class="block truncate w-full min-w-0"
                />
                <span class="sr-only" role="status" aria-live="polite">
                    {move || label.get()}
                </span>
                <Show when=move || detail.with(Option::is_some)>
                    <span
                        class="text-[11.5px] leading-[1.35] text-text-muted/85 font-mono tabular-nums truncate"
                        title=move || detail.get().unwrap_or_default()
                    >
                        {move || detail.get().unwrap_or_default()}
                    </span>
                </Show>
            </div>
        </div>
    }
}

fn spine_node_has_active_indicator(node: &SpineNode) -> bool {
    match node {
        SpineNode::Thinking(step) => step.streaming,
        SpineNode::ThinkingChain { steps, .. } => steps.iter().any(|step| step.streaming),
        SpineNode::Tool(tool) => tool.is_running(),
        SpineNode::Milestone(tool) => tool.status == ToolRunStatus::Running,
        SpineNode::ToolChain { tools, .. } => tools.iter().any(CollapsibleTool::is_running),
        SpineNode::ActivityChain { items, .. } => items.iter().any(|item| match item {
            QuietStep::Thinking(step) => step.streaming,
            QuietStep::Tool(tool) => tool.is_running(),
        }),
        SpineNode::ErrorGroup { .. }
        | SpineNode::Approval { .. }
        | SpineNode::Stopped { .. }
        | SpineNode::TurnError { .. }
        | SpineNode::SkillInjection { .. }
        | SpineNode::SystemNotice { .. } => false,
    }
}

fn segment_has_active_indicator(segment: &AssistantSegment) -> bool {
    match segment {
        AssistantSegment::Prose { streaming, .. } => *streaming,
        AssistantSegment::CommandOutput { .. } => false,
        AssistantSegment::Spine(nodes) => nodes.iter().any(spine_node_has_active_indicator),
    }
}

#[component]
fn KeyedTurnSlot(
    role: ChatSurfaceRole,
    turn_key: String,
    turns: Memo<Vec<TurnItem>>,
    active_working: Memo<bool>,
    run_status: Memo<Option<ManagerRunStatusDto>>,
    project_id: Memo<String>,
    project_root: Memo<String>,
    worktree_id: Memo<Option<String>>,
    conversation_id: Memo<Option<i64>>,
    attachment_base_url: Memo<Option<String>>,
    ui: SpineUiState,
    callbacks: SpineCallbacks,
    recovery_ctx: SpineRecoveryCtx,
    subagents: Option<SubagentSpineContext>,
    read_only: bool,
) -> impl IntoView {
    let consent = use_context::<HarnessConsentCtx>();
    let lookup_key = StoredValue::new(turn_key);
    let turn = Memo::new(move |_| {
        lookup_key.with_value(|wanted| {
            turns.with(|list| list.iter().find(|item| item.key() == wanted).cloned())
        })
    });
    let working_placement = Memo::new(move |_| {
        let is_active = active_working.get();
        lookup_key.with_value(|wanted| {
            turns.with(|list| {
                list.last().map_or(ActiveWorkingPlacement::None, |last| {
                    assistant_working_placement(last, last.key() == wanted, is_active)
                })
            })
        })
    });
    let show_working_row =
        Memo::new(move |_| working_placement.get() == ActiveWorkingPlacement::WorkingRow);
    let inline_working = Memo::new(move |_| {
        (working_placement.get() == ActiveWorkingPlacement::TrailingQuietNode).then(|| {
            run_status.with(|status| {
                resolve_working_status(status.as_ref(), |id| resolve_harness_name(consent, id))
            })
        })
    });

    view! {
        {move || {
            turn.get().map(|item| match item {
                TurnItem::User {
                    block_id,
                    prev_block_id,
                    branch_prev_block_id,
                    content,
                    attachments,
                    ..
                } => view! {
                    <UserMessageItem
                        role=role
                        block_id=block_id
                        prev_block_id=prev_block_id
                        branch_prev_block_id=branch_prev_block_id
                        content=content
                        attachments=attachments
                        project_id=project_id
                        project_root=project_root
                        worktree_id=worktree_id
                        conversation_id=conversation_id
                        attachment_base_url=attachment_base_url
                        ui=ui
                        callbacks=callbacks
                        recovery_ctx=recovery_ctx
                        read_only=read_only
                    />
                }
                .into_any(),
                TurnItem::Assistant { segments, .. } => view! {
                    <AssistantTurnItem
                        role=role
                        segments=segments
                        show_working=show_working_row
                        inline_working=inline_working
                        run_status=run_status
                        project_id=project_id
                        project_root=project_root
                        worktree_id=worktree_id
                        conversation_id=conversation_id
                        ui=ui
                        recovery_ctx=recovery_ctx
                        on_open_task=callbacks.open_task
                        show_toast=callbacks.show_toast
                        subagents=subagents
                    />
                }
                .into_any(),
                TurnItem::ModelSwitch {
                    from_harness,
                    from_model,
                    to_harness,
                    to_model,
                    compacted,
                    ..
                } => view! {
                    <ModelSwitchDivider
                        from_harness=from_harness
                        from_model=from_model
                        to_harness=to_harness
                        to_model=to_model
                        compacted=compacted
                    />
                }
                .into_any(),
                TurnItem::Compacted { reason, .. } => view! {
                    <CompactedDivider reason=reason />
                }
                .into_any(),
                TurnItem::ScratchFolderRecreated { detail, .. } => view! {
                    <ScratchFolderRecreatedDivider detail=detail />
                }
                .into_any(),
                TurnItem::ScheduledWake {
                    schedule_id,
                    label,
                    prompt,
                    fired_at,
                    ..
                } => view! {
                    <ScheduledWakeDivider
                        schedule_id=schedule_id
                        label=label
                        prompt=prompt
                        fired_at=fired_at
                    />
                }
                .into_any(),
                TurnItem::BoardNotification {
                    from_cursor,
                    to_cursor,
                    event_count,
                    markdown,
                    delivered_at,
                    ..
                } => view! {
                    <BoardNotificationDivider
                        from_cursor=from_cursor
                        to_cursor=to_cursor
                        event_count=event_count
                        markdown=markdown
                        delivered_at=delivered_at
                    />
                }
                .into_any(),
                TurnItem::SubagentNotification {
                    subagent_id,
                    role,
                    status,
                    summary,
                    notified_at,
                    ..
                } => view! {
                    <SubagentNotificationDivider
                        subagent_id=subagent_id
                        role=role
                        status=status
                        summary=summary
                        notified_at=notified_at
                        subagents=subagents
                    />
                }
                .into_any(),
                TurnItem::SlashCommand {
                    name,
                    args,
                    harness,
                    ..
                } => view! {
                    <SlashCommandItem
                        name=name
                        args=args
                        harness=harness
                    />
                }
                .into_any(),
            })
        }}
    }
}

#[component]
fn ModelSwitchDivider(
    from_harness: Option<HarnessId>,
    from_model: Option<String>,
    to_harness: HarnessId,
    to_model: String,
    compacted: bool,
) -> impl IntoView {
    let consent = use_context::<HarnessConsentCtx>();
    let labels = Memo::new(move |_| {
        format_model_switch_labels(
            from_harness.as_ref(),
            from_model.as_deref(),
            &to_harness,
            &to_model,
            |id| resolve_harness_name(consent, id),
        )
    });
    let aria_label = move || {
        labels.with(|(from_label, to_label)| match (from_label, compacted) {
            (Some(from), true) => {
                format!("Switched model from {from} to {to_label}, context compacted")
            }
            (Some(from), false) => format!("Switched model from {from} to {to_label}"),
            (None, true) => format!("Switched model to {to_label}, context compacted"),
            (None, false) => format!("Switched model to {to_label}"),
        })
    };

    view! {
        <div
            class="w-full flex items-center gap-3 min-w-0 py-0.5 select-none"
            role="separator"
            aria-label=aria_label
        >
            <span class="flex-1 h-px bg-divider min-w-[16px]" aria-hidden="true"></span>
            <span class="inline-flex items-center gap-1.5 max-w-full min-w-0 px-2.5 py-1 rounded-full bg-well/80 shadow-[inset_0_0_0_1px_var(--border)] text-[11.5px] leading-[1.3] text-text-muted">
                {move || {
                    let (from_label, to_label) = labels.get();
                    let to_title = to_label.clone();
                    match from_label {
                        Some(from) => {
                            let from_title = from.clone();
                            view! {
                                <span
                                    class="truncate max-w-[180px] max-sm:max-w-[110px]"
                                    title=from_title
                                >
                                    {from}
                                </span>
                                <IconArrowRight class="!w-3 !h-3 text-text-muted/80 flex-none" />
                                <span
                                    class="font-medium text-text truncate max-w-[180px] max-sm:max-w-[110px]"
                                    title=to_title
                                >
                                    {to_label}
                                </span>
                            }
                            .into_any()
                        }
                        None => view! {
                            <IconArrowRight class="!w-3 !h-3 text-text-muted/80 flex-none" />
                            <span class="whitespace-nowrap flex-none">"Switched to"</span>
                            <span
                                class="font-medium text-text truncate max-w-[220px] max-sm:max-w-[150px]"
                                title=to_title
                            >
                                {to_label}
                            </span>
                        }
                        .into_any(),
                    }
                }}
                {compacted.then(|| view! {
                    <span class="text-text-muted/60 flex-none" aria-hidden="true">"·"</span>
                    <span class="whitespace-nowrap flex-none">"Compacted"</span>
                })}
            </span>
            <span class="flex-1 h-px bg-divider min-w-[16px]" aria-hidden="true"></span>
        </div>
    }
}

#[component]
fn CompactedDivider(reason: ManagerCompactionReason) -> impl IntoView {
    let consent = use_context::<HarnessConsentCtx>();
    let reason_label = Memo::new(move |_| {
        format_compaction_reason(&reason, |id| resolve_harness_name(consent, id))
    });
    let aria_label = move || {
        reason_label.with(|label| match label {
            Some(text) => format!("Context compacted ({text})"),
            None => String::from("Context compacted"),
        })
    };

    view! {
        <div
            class="w-full flex items-center gap-3 min-w-0 py-0.5 select-none"
            role="separator"
            aria-label=aria_label
        >
            <span class="flex-1 h-px bg-divider min-w-[16px]" aria-hidden="true"></span>
            <span class="inline-flex items-center gap-1.5 max-w-full min-w-0 px-2.5 py-1 rounded-full bg-well/80 shadow-[inset_0_0_0_1px_var(--border)] text-[11.5px] leading-[1.3] text-text-muted">
                <IconLayers class="!w-3 !h-3 text-text-muted/80 flex-none" />
                <span class="font-medium text-text whitespace-nowrap flex-none">
                    "Context compacted"
                </span>
                {move || {
                    reason_label.get().map(|label| {
                        let detail_title = label.clone();
                        view! {
                            <span class="truncate min-w-0" title=detail_title>
                                {format!("({label})")}
                            </span>
                        }
                    })
                }}
            </span>
            <span class="flex-1 h-px bg-divider min-w-[16px]" aria-hidden="true"></span>
        </div>
    }
}

#[component]
fn ScratchFolderRecreatedDivider(detail: Option<String>) -> impl IntoView {
    let detail_label = detail
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);
    let aria_label = match &detail_label {
        Some(path) => format!("Fresh temporary folder created ({path})"),
        None => String::from("Fresh temporary folder created"),
    };

    view! {
        <div
            class="w-full flex items-center gap-3 min-w-0 py-0.5 select-none"
            role="separator"
            aria-label=aria_label
        >
            <span class="flex-1 h-px bg-divider min-w-[16px]" aria-hidden="true"></span>
            <span class="inline-flex items-center gap-1.5 max-w-full min-w-0 px-2.5 py-1 rounded-full bg-well/80 shadow-[inset_0_0_0_1px_var(--border)] text-[11.5px] leading-[1.3] text-text-muted">
                <IconRefreshCw class="!w-3 !h-3 text-text-muted/80 flex-none" />
                <span class="font-medium text-text whitespace-nowrap flex-none">
                    "Fresh temporary folder created"
                </span>
                {detail_label.map(|path| {
                    let title = path.clone();
                    view! {
                        <span class="font-mono truncate min-w-0" title=title>
                            {path}
                        </span>
                    }
                })}
            </span>
            <span class="flex-1 h-px bg-divider min-w-[16px]" aria-hidden="true"></span>
        </div>
    }
}

#[component]
fn ScheduledWakeDivider(
    schedule_id: Option<i64>,
    label: Option<String>,
    prompt: String,
    fired_at: i64,
) -> impl IntoView {
    let title = label
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map_or_else(|| String::from("Scheduled wake"), str::to_owned);
    let schedule_ref = schedule_id.map(|id| format!("#{id}"));
    let fired_label = format_timestamp_utc(fired_at, UtcSecondsFormat::Always);
    let has_prompt = !prompt.trim().is_empty();
    let aria_label = match (&schedule_ref, &fired_label) {
        (Some(id_ref), Some(time_text)) => format!("{title} ({id_ref}) at {time_text}"),
        (Some(id_ref), None) => format!("{title} ({id_ref})"),
        (None, Some(time_text)) => format!("{title} at {time_text}"),
        (None, None) => title.clone(),
    };

    view! {
        <div
            class="w-full flex flex-col items-center gap-2 min-w-0 py-0.5"
            role="region"
            aria-label=aria_label
        >
            <div class="w-full flex items-center gap-3 min-w-0 select-none">
                <span class="flex-1 h-px bg-divider min-w-[16px]" aria-hidden="true"></span>
                <span class="inline-flex items-center gap-1.5 max-w-full min-w-0 px-2.5 py-1 rounded-full bg-info-bg/75 shadow-[inset_0_0_0_1px_var(--info-ring)] text-[11.5px] leading-[1.3] text-text-muted">
                    <IconClock class="!w-3 !h-3 text-info flex-none" />
                    <span class="font-medium text-text-strong truncate min-w-0">
                        {title}
                    </span>
                    {schedule_ref.map(|id_ref| view! {
                        <span class="font-mono tabular-nums text-info flex-none">
                            {id_ref}
                        </span>
                    })}
                    {fired_label.map(|time_text| view! {
                        <span class="text-text-muted/60 flex-none" aria-hidden="true">"·"</span>
                        <span class="font-mono tabular-nums whitespace-nowrap flex-none">
                            {time_text}
                        </span>
                    })}
                </span>
                <span class="flex-1 h-px bg-divider min-w-[16px]" aria-hidden="true"></span>
            </div>
            {has_prompt.then(|| view! {
                <div
                    class="bs-rim-left w-full max-w-[640px] px-3.5 py-2.5 text-[13px] leading-[1.55] text-text whitespace-pre-wrap break-words"
                    data-tone=RimTone::Info.as_data_tone()
                    on:pointermove=move |event| update_rim_pointer(&event)
                >
                    {prompt}
                </div>
            })}
        </div>
    }
}

#[component]
fn BoardNotificationDivider(
    from_cursor: i64,
    to_cursor: i64,
    event_count: u32,
    markdown: String,
    delivered_at: i64,
) -> impl IntoView {
    let change_label = if event_count == 1 {
        String::from("1 change")
    } else {
        format!("{event_count} changes")
    };
    let cursor_title = if from_cursor < to_cursor {
        format!("Cursor #{from_cursor} -> #{to_cursor}")
    } else {
        format!("Cursor #{to_cursor}")
    };
    let delivered_label = format_timestamp_utc(delivered_at, UtcSecondsFormat::Always);
    let aria_label = match &delivered_label {
        Some(time_text) => format!("Board update ({change_label}) at {time_text}"),
        None => format!("Board update ({change_label})"),
    };
    let body = StoredValue::new(markdown);
    let has_body = body.with_value(|text| !text.trim().is_empty());

    view! {
        <div
            class="w-full flex flex-col items-center gap-2 min-w-0 py-0.5"
            role="region"
            aria-label=aria_label
        >
            <div class="w-full flex items-center gap-3 min-w-0 select-none">
                <span class="flex-1 h-px bg-divider min-w-[16px]" aria-hidden="true"></span>
                <span
                    class="inline-flex items-center gap-1.5 max-w-full min-w-0 px-2.5 py-1 rounded-full bg-info-bg/75 shadow-[inset_0_0_0_1px_var(--info-ring)] text-[11.5px] leading-[1.3] text-text-muted"
                    title=cursor_title
                >
                    <IconBell class="!w-3 !h-3 text-info flex-none" />
                    <span class="font-medium text-text-strong whitespace-nowrap flex-none">
                        "Board update"
                    </span>
                    <span class="font-mono tabular-nums text-info whitespace-nowrap flex-none">
                        {change_label}
                    </span>
                    {delivered_label.map(|time_text| view! {
                        <span class="text-text-muted/60 flex-none" aria-hidden="true">"·"</span>
                        <span class="font-mono tabular-nums whitespace-nowrap flex-none">
                            {time_text}
                        </span>
                    })}
                </span>
                <span class="flex-1 h-px bg-divider min-w-[16px]" aria-hidden="true"></span>
            </div>
            {has_body.then(|| view! {
                <div
                    class="bs-rim-left w-full max-w-[640px] px-3.5 py-2.5"
                    data-tone=RimTone::Info.as_data_tone()
                    on:pointermove=move |event| update_rim_pointer(&event)
                >
                    {body.with_value(|raw| {
                        render_markdown(
                            raw,
                            MarkdownFileScope::none(),
                            "text-[13px] leading-[1.55] text-text gap-1.5 [&_p]:leading-[1.55]",
                        )
                    })}
                </div>
            })}
        </div>
    }
}

const SUBAGENT_NOTIFICATION_PILL_CLASS: &str = "inline-flex items-center gap-1.5 max-w-full min-w-0 px-2.5 py-1 rounded-full bg-well/80 shadow-[inset_0_0_0_1px_var(--border)] text-[11.5px] leading-[1.3] text-text-muted";
const SUBAGENT_NOTIFICATION_SUMMARY_CLASS: &str = "bs-rim-left w-full max-w-[640px] px-3.5 py-2.5 text-[13px] leading-[1.55] text-text whitespace-pre-wrap break-words";

const fn subagent_notification_tone(status: ManagerSubagentStatus) -> RimTone {
    match status {
        ManagerSubagentStatus::Completed => RimTone::Done,
        ManagerSubagentStatus::Failed => RimTone::Failed,
        ManagerSubagentStatus::Stopped => RimTone::Warn,
        ManagerSubagentStatus::Running | ManagerSubagentStatus::Unknown => RimTone::Neutral,
    }
}

fn render_subagent_notification_icon(status: ManagerSubagentStatus) -> AnyView {
    match status {
        ManagerSubagentStatus::Completed => view! {
            <IconCheck class="!w-3 !h-3 text-done flex-none" />
        }
        .into_any(),
        ManagerSubagentStatus::Failed => view! {
            <IconAlertCircle class="!w-3 !h-3 text-danger-text flex-none" />
        }
        .into_any(),
        ManagerSubagentStatus::Stopped => view! {
            <IconStop class="!w-3 !h-3 text-text-muted flex-none" />
        }
        .into_any(),
        ManagerSubagentStatus::Running | ManagerSubagentStatus::Unknown => view! {
            <IconBell class="!w-3 !h-3 text-info flex-none" />
        }
        .into_any(),
    }
}

fn render_subagent_notification_pill_content(
    status: ManagerSubagentStatus,
    title: Memo<String>,
    id_ref: Option<String>,
    status_label: &'static str,
    notified_label: Option<String>,
) -> impl IntoView {
    view! {
        {render_subagent_notification_icon(status)}
        <span class="font-medium text-text-strong truncate min-w-0">
            {move || title.get()}
        </span>
        {id_ref.map(|id_text| view! {
            <span class="font-mono tabular-nums text-text-muted flex-none">
                {id_text}
            </span>
        })}
        <span class="whitespace-nowrap flex-none">
            {status_label}
        </span>
        {notified_label.map(|time_text| view! {
            <span class="text-text-muted/60 flex-none" aria-hidden="true">"·"</span>
            <span class="font-mono tabular-nums whitespace-nowrap flex-none">
                {time_text}
            </span>
        })}
    }
}

fn render_subagent_notification_summary(
    status: ManagerSubagentStatus,
    summary: String,
    inspect_target: Option<(i64, Callback<i64>)>,
) -> AnyView {
    let tone = subagent_notification_tone(status);
    match inspect_target {
        Some((sid, inspect_cb)) => view! {
            <button
                type="button"
                class=format!("{SUBAGENT_NOTIFICATION_SUMMARY_CLASS} text-left cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2")
                data-tone=tone.as_data_tone()
                on:pointermove=move |event| update_rim_pointer(&event)
                on:click=move |_| inspect_cb.run(sid)
            >
                {summary}
            </button>
        }
        .into_any(),
        None => view! {
            <div
                class=SUBAGENT_NOTIFICATION_SUMMARY_CLASS
                data-tone=tone.as_data_tone()
                on:pointermove=move |event| update_rim_pointer(&event)
            >
                {summary}
            </div>
        }
        .into_any(),
    }
}

#[component]
fn SubagentNotificationDivider(
    subagent_id: Option<i64>,
    role: String,
    status: ManagerSubagentStatus,
    summary: String,
    notified_at: i64,
    subagents: Option<SubagentSpineContext>,
) -> impl IntoView {
    let status_label = format_subagent_status_label(status);
    let fallback_title = StoredValue::new(if role.trim().is_empty() {
        String::from("Subagent")
    } else {
        role.trim().to_owned()
    });
    let title = Memo::new(move |_| {
        let review_title = subagent_id.and_then(|sid| {
            subagents?.subagents.with(|list| {
                let sub = find_subagent_by_id(list, sid)?;
                let review = sub.review.as_ref()?;
                let display = lens_display_info(&review.lens_id, &review.lens_title);
                Some(format!("Code Review \u{00b7} {}", display.full_name))
            })
        });
        review_title.unwrap_or_else(|| fallback_title.get_value())
    });
    let id_ref = subagent_id.map(|id| format!("#{id}"));
    let notified_label = format_timestamp_utc(notified_at, UtcSecondsFormat::Always);
    let has_summary = !summary.trim().is_empty();
    let id_ref_for_aria = StoredValue::new(id_ref.clone());
    let notified_for_aria = StoredValue::new(notified_label.clone());
    let aria_label = Memo::new(move |_| {
        let cur_title = title.get();
        id_ref_for_aria.with_value(|id_opt| {
            notified_for_aria.with_value(|time_opt| match (id_opt, time_opt) {
                (Some(id_text), Some(time_text)) => {
                    format!("Subagent {cur_title} ({id_text}) {status_label} at {time_text}")
                }
                (Some(id_text), None) => format!("Subagent {cur_title} ({id_text}) {status_label}"),
                (None, Some(time_text)) => {
                    format!("Subagent {cur_title} {status_label} at {time_text}")
                }
                (None, None) => format!("Subagent {cur_title} {status_label}"),
            })
        })
    });
    let inspect_target = subagent_id.zip(subagents.map(|ctx| ctx.on_inspect));
    let pill_content = render_subagent_notification_pill_content(
        status,
        title,
        id_ref,
        status_label,
        notified_label,
    );

    view! {
        <div
            class="w-full flex flex-col items-center gap-2 min-w-0 py-0.5"
            role="region"
            aria-label=move || aria_label.get()
        >
            <div class="w-full flex items-center gap-3 min-w-0 select-none">
                <span class="flex-1 h-px bg-divider min-w-[16px]" aria-hidden="true"></span>
                {match inspect_target {
                    Some((sid, inspect_cb)) => {
                        view! {
                            <button
                                type="button"
                                aria-label=move || format!("Inspect {}", aria_label.get())
                                class=format!("{SUBAGENT_NOTIFICATION_PILL_CLASS} hover:bg-hover hover:text-text-strong cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2")
                                on:click=move |_| inspect_cb.run(sid)
                            >
                                {pill_content}
                                <IconChevronRight class="!w-3 !h-3 text-text-muted flex-none" />
                            </button>
                        }
                        .into_any()
                    }
                    None => view! {
                        <span class=SUBAGENT_NOTIFICATION_PILL_CLASS>
                            {pill_content}
                        </span>
                    }
                    .into_any(),
                }}
                <span class="flex-1 h-px bg-divider min-w-[16px]" aria-hidden="true"></span>
            </div>
            {has_summary.then(|| render_subagent_notification_summary(status, summary, inspect_target))}
        </div>
    }
}

fn format_compaction_reason<F>(reason: &ManagerCompactionReason, harness_name: F) -> Option<String>
where
    F: Fn(&HarnessId) -> String,
{
    match reason {
        ManagerCompactionReason::Automatic => Some(String::from("Automatic")),
        ManagerCompactionReason::Manual => Some(String::from("Manual")),
        ManagerCompactionReason::Handoff { from_harness } => {
            Some(format!("Handed off from {}", harness_name(from_harness)))
        }
        ManagerCompactionReason::Unknown => None,
    }
}

fn format_model_switch_labels<F>(
    from_harness: Option<&HarnessId>,
    from_model: Option<&str>,
    to_harness: &HarnessId,
    to_model: &str,
    harness_name: F,
) -> (Option<String>, String)
where
    F: Fn(&HarnessId) -> String,
{
    let cleaned_from = from_model.map(str::trim).filter(|text| !text.is_empty());
    let cleaned_to = to_model.trim();
    let to_base = if cleaned_to.is_empty() {
        harness_name(to_harness)
    } else {
        cleaned_to.to_owned()
    };
    let Some(from_base) = cleaned_from else {
        return (None, to_base);
    };
    let same_name_cross_harness =
        from_base == to_base && from_harness.is_some_and(|harness| harness != to_harness);
    if same_name_cross_harness && let Some(prev_harness) = from_harness {
        (
            Some(format!("{from_base} ({})", harness_name(prev_harness))),
            format!("{to_base} ({})", harness_name(to_harness)),
        )
    } else {
        (Some(from_base.to_owned()), to_base)
    }
}

#[component]
fn UserMessageItem(
    role: ChatSurfaceRole,
    block_id: i64,
    prev_block_id: Option<i64>,
    branch_prev_block_id: Option<i64>,
    content: String,
    attachments: Vec<AttachmentBlockDto>,
    project_id: Memo<String>,
    project_root: Memo<String>,
    worktree_id: Memo<Option<String>>,
    conversation_id: Memo<Option<i64>>,
    attachment_base_url: Memo<Option<String>>,
    ui: SpineUiState,
    callbacks: SpineCallbacks,
    recovery_ctx: SpineRecoveryCtx,
    read_only: bool,
) -> impl IntoView {
    let original = StoredValue::new(content);
    let stored_attachments = StoredValue::new(attachments);
    let is_editing = Memo::new(move |_| {
        !read_only
            && ui
                .editing
                .with(|state| state.as_ref().is_some_and(|(id, _)| *id == block_id))
    });
    let fork_open = Memo::new(move |_| !read_only && ui.fork_menu_block.get() == Some(block_id));

    view! {
        <div class="group self-end max-w-[78%] max-md:max-w-[88%] flex flex-col items-end gap-1.5 min-w-0">
            <Show
                when=move || is_editing.get()
                fallback=move || {
                    view! {
                        <UserBubbleDisplay
                            role=role
                            block_id=block_id
                            branch_prev_block_id=branch_prev_block_id
                            original=original
                            attachments=stored_attachments
                            project_id=project_id
                            project_root=project_root
                            worktree_id=worktree_id
                            conversation_id=conversation_id
                            attachment_base_url=attachment_base_url
                            fork_open=fork_open
                            ui=ui
                            callbacks=callbacks
                            recovery_ctx=recovery_ctx
                            read_only=read_only
                        />
                    }
                }
            >
                <UserInlineEditor
                    block_id=block_id
                    prev_block_id=prev_block_id
                    ui=ui
                    on_edit_fork=callbacks.edit_fork
                />
            </Show>
        </div>
    }
}

#[component]
fn UserBubbleDisplay(
    role: ChatSurfaceRole,
    block_id: i64,
    branch_prev_block_id: Option<i64>,
    original: StoredValue<String>,
    attachments: StoredValue<Vec<AttachmentBlockDto>>,
    project_id: Memo<String>,
    project_root: Memo<String>,
    worktree_id: Memo<Option<String>>,
    conversation_id: Memo<Option<i64>>,
    attachment_base_url: Memo<Option<String>>,
    fork_open: Memo<bool>,
    ui: SpineUiState,
    callbacks: SpineCallbacks,
    recovery_ctx: SpineRecoveryCtx,
    read_only: bool,
) -> impl IntoView {
    let attachment_list = attachments.get_value();
    let has_attachments = !attachment_list.is_empty();
    let has_text = original.with_value(|raw| !raw.trim().is_empty());
    let run_turn_action = Memo::new(move |_| recovery_ctx.unanswered_turn_action(block_id));

    view! {
        {has_attachments.then(|| view! {
            <AttachmentBlockList
                attachments=attachment_list
                    .into_iter()
                    .map(AttachmentBlockItem::from_storage_dto)
                    .collect()
                base_url=attachment_base_url
                align_end=true
            />
        })}
        {has_text.then(|| view! {
            <div class="px-4 py-[11px] rounded-[18px] rounded-br-[6px] bg-surface shadow-[inset_0_0_0_1px_var(--border-strong)] max-w-full min-w-0">
                {move || {
                    let pid = project_id.get();
                    let root = project_root.get();
                    let wt_id = worktree_id.get();
                    let conv_id = conversation_id.get();
                    original.with_value(|raw| {
                        render_markdown_preserving_breaks(
                            raw,
                            MarkdownFileScope::for_chat(role, &pid, &root, wt_id.as_deref(), conv_id),
                            "text-[14px] leading-[1.6] text-text-strong gap-2 [&_p]:leading-[1.7]",
                        )
                    })
                }}
            </div>
        })}
        {(!read_only).then(|| {
            view! {
                <div class="flex items-center gap-1.5">
                    {move || {
                        run_turn_action.get().map(|action| {
                            let mode = action.preferred_run_turn_mode();
                            let target_block_id = action.target_block_id;
                            let disabled = action.is_disabled();
                            let spinning = action.in_flight_mode.is_some();
                            view! {
                                <button
                                    type="button"
                                    disabled=disabled
                                    title=role.run_turn_tooltip()
                                    class="h-7 px-2.5 rounded-[8px] inline-flex items-center gap-1.5 text-[12px] font-medium bg-surface text-text-strong shadow-[inset_0_0_0_1px_var(--border-strong)] hover:bg-hover cursor-pointer disabled:opacity-55 disabled:cursor-default transition-colors"
                                    on:click=move |event| {
                                        event.stop_propagation();
                                        recovery_ctx.on_recover.run((target_block_id, mode));
                                    }
                                >
                                    {if spinning {
                                        view! { <Spinner class="!w-3 !h-3 flex-none" /> }.into_any()
                                    } else {
                                        view! { <IconPlay class="!w-3 h-3 flex-none" /> }.into_any()
                                    }}
                                    <span>"Run turn"</span>
                                </button>
                            }
                        })
                    }}
                    <UserBubbleActions
                        block_id=block_id
                        branch_prev_block_id=branch_prev_block_id
                        original=original
                        has_text=has_text
                        has_attachments=has_attachments
                        fork_open=fork_open
                        ui=ui
                        callbacks=callbacks
                    />
                </div>
            }
        })}
    }
}

#[component]
fn UserBubbleActions(
    block_id: i64,
    branch_prev_block_id: Option<i64>,
    original: StoredValue<String>,
    has_text: bool,
    has_attachments: bool,
    fork_open: Memo<bool>,
    ui: SpineUiState,
    callbacks: SpineCallbacks,
) -> impl IntoView {
    let draft_availability = branch_into_draft_availability(has_text, has_attachments);
    let acts_cls = move || {
        if fork_open.get() {
            "relative flex items-center gap-0.5 opacity-100 transition-opacity"
        } else {
            "relative flex items-center gap-0.5 opacity-0 group-hover:opacity-100 group-focus-within:opacity-100 max-md:opacity-100 transition-opacity"
        }
    };

    view! {
        <div class=acts_cls on:click=move |event| event.stop_propagation()>
            {has_text.then(|| view! {
                <button
                    type="button"
                    aria-label="Edit message"
                    title="Edit message"
                    class="w-7 h-7 rounded-[8px] grid place-items-center text-text-muted hover:bg-hover hover:text-text-strong cursor-pointer transition-colors"
                    on:click=move |_| {
                        ui.fork_menu_block.set(None);
                        ui.editing.set(Some((block_id, original.get_value())));
                    }
                >
                    <IconPencil class="!w-3.5 !h-3.5" />
                </button>
            })}
            <button
                type="button"
                aria-label="Fork conversation"
                title="Fork conversation"
                aria-haspopup="menu"
                aria-expanded=move || if fork_open.get() { "true" } else { "false" }
                class="w-7 h-7 rounded-[8px] grid place-items-center text-text-muted hover:bg-hover hover:text-text-strong cursor-pointer transition-colors"
                on:click=move |_| {
                    ui.fork_menu_block.update(|open| {
                        *open = if *open == Some(block_id) {
                            None
                        } else {
                            Some(block_id)
                        };
                    });
                }
            >
                <IconGitFork class="!w-3.5 !h-3.5" />
            </button>
            <Show when=move || fork_open.get()>
                <div
                    class=format!(
                        "{POP_SHEET} absolute right-0 top-[calc(100%+4px)] w-[272px] p-1 z-[60] flex flex-col gap-0.5"
                    )
                    role="menu"
                >
                    <button
                        type="button"
                        role="menuitem"
                        title=FORK_RERUN_OPTION.description
                        class="w-full px-2.5 py-2 rounded-[8px] flex items-start gap-2.5 text-left text-text hover:bg-hover hover:text-text-strong cursor-pointer transition-colors"
                        on:click=move |_| {
                            ui.fork_menu_block.set(None);
                            callbacks.rerun_fork.run(block_id);
                        }
                    >
                        <IconGitFork class="!w-3.5 !h-3.5 mt-0.5 text-text-muted flex-none" />
                        <span class="flex flex-col gap-0.5 min-w-0">
                            <span class="text-[13px] font-medium leading-[1.3]">
                                {FORK_RERUN_OPTION.label}
                            </span>
                            <span class="text-[11.5px] leading-[1.35] text-text-muted">
                                {FORK_RERUN_OPTION.description}
                            </span>
                        </span>
                    </button>
                    {draft_availability.show_option.then(|| view! {
                        <button
                            type="button"
                            role="menuitem"
                            title=FORK_BRANCH_DRAFT_OPTION.description
                            class="w-full px-2.5 py-2 rounded-[8px] flex items-start gap-2.5 text-left text-text hover:bg-hover hover:text-text-strong cursor-pointer transition-colors"
                            on:click=move |_| {
                                ui.fork_menu_block.set(None);
                                callbacks.branch_into_draft.run(BranchIntoDraftRequest {
                                    prev_block_id: branch_prev_block_id,
                                    content: original.get_value(),
                                    dropped_attachments: draft_availability.drops_attachments,
                                });
                            }
                        >
                            <IconMessageSquare class="!w-3.5 !h-3.5 mt-0.5 text-text-muted flex-none" />
                            <span class="flex flex-col gap-0.5 min-w-0">
                                <span class="text-[13px] font-medium leading-[1.3]">
                                    {FORK_BRANCH_DRAFT_OPTION.label}
                                </span>
                                <span class="text-[11.5px] leading-[1.35] text-text-muted">
                                    {FORK_BRANCH_DRAFT_OPTION.description}
                                </span>
                            </span>
                        </button>
                    })}
                </div>
            </Show>
        </div>
    }
}

#[component]
fn UserInlineEditor(
    block_id: i64,
    prev_block_id: Option<i64>,
    ui: SpineUiState,
    on_edit_fork: Callback<(Option<i64>, String)>,
) -> impl IntoView {
    let textarea_ref = NodeRef::<Textarea>::new();

    let focus = Effect::new(move || {
        if let Some(el) = textarea_ref.get()
            && let Err(err) = el.focus()
        {
            web_sys::console::warn_2(&"edit textarea focus failed".into(), &err);
        }
    });
    on_cleanup(move || focus.stop());

    let current_text = move || {
        ui.editing.with(|state| {
            state
                .as_ref()
                .filter(|(id, _)| *id == block_id)
                .map_or_else(String::new, |(_, text)| text.clone())
        })
    };

    let submit_edit = move || {
        let next = current_text();
        let trimmed = next.trim();
        if trimmed.is_empty() {
            return;
        }
        ui.editing.set(None);
        on_edit_fork.run((prev_block_id, trimmed.to_owned()));
    };

    let on_keydown = move |event: KeyboardEvent| {
        if event.is_composing() {
            return;
        }
        let modifiers = super::composer::KeyModifiers::from_event(&event);
        if super::composer::is_newline_shortcut(&event.key(), &event.code(), modifiers) {
            event.prevent_default();
            if let Some(el) = textarea_ref.try_get_untracked().flatten() {
                let (next, _) = super::composer::insert_newline_in_textarea(&el);
                ui.editing.set(Some((block_id, next)));
            }
        } else if event.key() == "Escape" {
            event.prevent_default();
            ui.editing.set(None);
        } else if event.key() == "Enter" && (event.meta_key() || event.ctrl_key()) {
            event.prevent_default();
            submit_edit();
        }
    };

    view! {
        <div
            class="w-[min(560px,calc(100vw-48px))] max-w-full rounded-[16px] bg-surface shadow-[inset_0_0_0_1px_var(--border-strong)] p-3 flex flex-col gap-2"
            on:click=move |event| event.stop_propagation()
        >
            <textarea
                node_ref=textarea_ref
                rows="3"
                aria-label="Edit user message"
                class="w-full min-h-[72px] border-0 outline-none resize-y bg-transparent text-text-strong text-[14px] leading-[1.6]"
                prop:value=current_text
                on:input=move |event| {
                    ui.editing.set(Some((block_id, event_target_value(&event))));
                }
                on:keydown=on_keydown
            ></textarea>
            <div class="flex items-center justify-end gap-1.5">
                <button
                    type="button"
                    class=BTN
                    on:click=move |_| ui.editing.set(None)
                >
                    "Cancel"
                </button>
                <button
                    type="button"
                    class=BTN_PRIMARY
                    disabled=move || current_text().trim().is_empty()
                    on:click=move |_| submit_edit()
                >
                    "Save & Fork"
                </button>
            </div>
        </div>
    }
}

#[component]
fn SlashCommandItem(name: String, args: String, harness: String) -> impl IntoView {
    let consent = use_context::<HarnessConsentCtx>();
    let command_label = format!("/{name}");
    let trimmed_args = args.trim().to_owned();
    let has_args = !trimmed_args.is_empty();
    let aria_label = if has_args {
        format!("Slash command {command_label} {trimmed_args}")
    } else {
        format!("Slash command {command_label}")
    };
    let title = {
        let aria_for_title = aria_label.clone();
        Memo::new(move |_| {
            let trimmed = harness.trim();
            if trimmed.is_empty() {
                return aria_for_title.clone();
            }
            let display = HarnessId::parse(trimmed).map_or_else(
                |_| trimmed.to_owned(),
                |id| resolve_harness_name(consent, &id),
            );
            format!("{aria_for_title} ({display})")
        })
    };

    view! {
        <div class="self-end max-w-[78%] max-md:max-w-[88%] flex flex-col items-end min-w-0">
            <div
                role="group"
                aria-label=aria_label
                title=move || title.get()
                class="inline-flex items-baseline gap-2 max-w-full min-w-0 px-3 py-1.5 rounded-[12px] bg-well shadow-[inset_0_0_0_1px_var(--border)]"
            >
                <IconTerminal class="!w-3.5 !h-3.5 self-center text-text-muted flex-none" />
                <span class="font-mono text-[13px] font-semibold text-text-strong whitespace-nowrap flex-none">
                    {command_label}
                </span>
                {has_args.then(|| view! {
                    <span class="font-mono text-[12.5px] text-text-muted [overflow-wrap:anywhere] min-w-0">
                        {trimmed_args}
                    </span>
                })}
            </div>
        </div>
    }
}

fn segment_copy_text(segment: &AssistantSegment) -> Option<&str> {
    match segment {
        AssistantSegment::Prose { content, .. }
        | AssistantSegment::CommandOutput { content, .. }
            if !content.trim().is_empty() =>
        {
            Some(content.as_str())
        }
        AssistantSegment::Spine(_)
        | AssistantSegment::Prose { .. }
        | AssistantSegment::CommandOutput { .. } => None,
    }
}

fn final_copy_target(segments: &[AssistantSegment]) -> Option<(usize, String)> {
    let end_idx = segments
        .iter()
        .rposition(|segment| segment_copy_text(segment).is_some())?;
    let mut start_idx = end_idx;
    while start_idx > 0 {
        if matches!(segments[start_idx - 1], AssistantSegment::Spine(_)) {
            break;
        }
        start_idx -= 1;
    }
    let parts: Vec<&str> = segments[start_idx..=end_idx]
        .iter()
        .filter_map(segment_copy_text)
        .collect();
    if parts.is_empty() {
        return None;
    }
    Some((end_idx, parts.join("\n\n")))
}

#[component]
fn AssistantTurnItem(
    role: ChatSurfaceRole,
    segments: Vec<AssistantSegment>,
    show_working: Memo<bool>,
    inline_working: Memo<Option<InlineWorkingStatus>>,
    run_status: Memo<Option<ManagerRunStatusDto>>,
    project_id: Memo<String>,
    project_root: Memo<String>,
    worktree_id: Memo<Option<String>>,
    conversation_id: Memo<Option<i64>>,
    ui: SpineUiState,
    recovery_ctx: SpineRecoveryCtx,
    on_open_task: Callback<i64>,
    show_toast: Callback<(String, bool)>,
    subagents: Option<SubagentSpineContext>,
) -> impl IntoView {
    let copy_target = final_copy_target(&segments);
    let copy_idx = copy_target.as_ref().map(|(idx, _)| *idx);
    let copy_text = copy_target.map(|(_, text)| text);

    let segment_count = segments.len();
    let ends_with_spine = matches!(segments.last(), Some(AssistantSegment::Spine(_)));

    view! {
        <div class="group min-w-0 flex flex-col gap-3">
            {segments
                .into_iter()
                .enumerate()
                .map(|(idx, segment)| {
                    let is_last = idx + 1 == segment_count;
                    match segment {
                        AssistantSegment::Spine(nodes) => view! {
                            <SpineRun
                                role=role
                                nodes=nodes
                                show_trailing_working=is_last.then_some(show_working)
                                trailing_inline_working=is_last.then_some(inline_working)
                                run_status=run_status
                                expanded=ui.expanded
                                project_id=project_id
                                project_root=project_root
                                worktree_id=worktree_id
                                conversation_id=conversation_id
                                recovery_ctx=recovery_ctx
                                on_open_task=on_open_task
                                subagents=subagents
                            />
                        }
                        .into_any(),
                        AssistantSegment::Prose { content, streaming } => {
                            let trailing_copy =
                                (copy_idx == Some(idx)).then(|| copy_text.clone()).flatten();
                            view! {
                                <div class="min-w-0 flex flex-col gap-1.5">
                                    {move || {
                                        let pid = project_id.get();
                                        let root = project_root.get();
                                        let wt_id = worktree_id.get();
                                        let conv_id = conversation_id.get();
                                        render_markdown_prose(
                                            &content,
                                            MarkdownFileScope::for_chat(
                                                role,
                                                &pid,
                                                &root,
                                                wt_id.as_deref(),
                                                conv_id,
                                            ),
                                            streaming,
                                        )
                                    }}
                                    {trailing_copy.map(|markdown| {
                                        view! {
                                            <div class="flex items-center">
                                                <RichCopyButton
                                                    markdown=markdown
                                                    show_toast=show_toast
                                                />
                                            </div>
                                        }
                                    })}
                                </div>
                            }
                            .into_any()
                        }
                        AssistantSegment::CommandOutput { content, is_error } => {
                            let trailing_copy =
                                (copy_idx == Some(idx)).then(|| copy_text.clone()).flatten();
                            let pre_cls = if is_error {
                                "m-0 min-w-0 rounded-[12px] bg-danger-bg shadow-[inset_0_0_0_1px_var(--danger-ring)] px-3.5 py-2.5 max-h-[320px] overflow-y-auto whitespace-pre-wrap break-words font-mono text-[12px] leading-[1.55] text-danger-text focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
                            } else {
                                "m-0 min-w-0 rounded-[12px] bg-well shadow-[inset_0_0_0_1px_var(--border)] px-3.5 py-2.5 max-h-[320px] overflow-y-auto whitespace-pre-wrap break-words font-mono text-[12px] leading-[1.55] text-text focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
                            };
                            view! {
                                <div class="min-w-0 flex flex-col gap-1.5">
                                    <pre tabindex="0" class=pre_cls>{content}</pre>
                                    {trailing_copy.map(|markdown| {
                                        view! {
                                            <div class="flex items-center">
                                                <RichCopyButton
                                                    markdown=markdown
                                                    show_toast=show_toast
                                                />
                                            </div>
                                        }
                                    })}
                                </div>
                            }
                            .into_any()
                        }
                    }
                })
                .collect_view()}
            <Show when=move || !ends_with_spine && show_working.get()>
                <div class="flex flex-col gap-2 min-w-0">
                    <WorkingSpineRow run_status=run_status />
                </div>
            </Show>
        </div>
    }
}

#[component]
fn SpineRun(
    role: ChatSurfaceRole,
    nodes: Vec<SpineNode>,
    show_trailing_working: Option<Memo<bool>>,
    trailing_inline_working: Option<Memo<Option<InlineWorkingStatus>>>,
    run_status: Memo<Option<ManagerRunStatusDto>>,
    expanded: RwSignal<HashSet<ExpandKey>>,
    project_id: Memo<String>,
    project_root: Memo<String>,
    worktree_id: Memo<Option<String>>,
    conversation_id: Memo<Option<i64>>,
    recovery_ctx: SpineRecoveryCtx,
    on_open_task: Callback<i64>,
    subagents: Option<SubagentSpineContext>,
) -> impl IntoView {
    let total = nodes.len();
    let file_scope = ExplorationFileScope {
        role,
        project_id,
        project_root,
        worktree_id,
        conversation_id,
    };
    view! {
        <div class="flex flex-col gap-2 min-w-0">
            {nodes
                .into_iter()
                .enumerate()
                .map(|(idx, node)| {
                    let is_last_node = idx + 1 == total;
                    let inline_working = is_last_node.then_some(trailing_inline_working).flatten();
                    let has_next = Signal::derive(move || {
                        idx + 1 < total || show_trailing_working.is_some_and(|show| show.get())
                    });
                    match node {
                        SpineNode::Thinking(step) => view! {
                            <ThinkingSpineRow
                                step=step
                                has_next=has_next
                                expanded=expanded
                                inline_working=inline_working
                            />
                        }
                        .into_any(),
                        SpineNode::ThinkingChain { id, steps } => view! {
                            <ThinkingChainRow
                                id=id
                                steps=steps
                                has_next=has_next
                                expanded=expanded
                                inline_working=inline_working
                            />
                        }
                        .into_any(),
                        SpineNode::Tool(tool) => view! {
                            <StandaloneToolRow
                                tool=tool
                                has_next=has_next
                                expanded=expanded
                                file_scope=file_scope
                                inline_working=inline_working
                            />
                        }
                        .into_any(),
                        SpineNode::ToolChain { id, tools } => view! {
                            <ToolChainRow
                                id=id
                                tools=tools
                                has_next=has_next
                                expanded=expanded
                                file_scope=file_scope
                                inline_working=inline_working
                            />
                        }
                        .into_any(),
                        SpineNode::ActivityChain { id, items } => view! {
                            <ActivityChainRow
                                id=id
                                items=items
                                has_next=has_next
                                expanded=expanded
                                file_scope=file_scope
                                inline_working=inline_working
                            />
                        }
                        .into_any(),
                        SpineNode::ErrorGroup { id, tools } => view! {
                            <ErrorGroupRow
                                id=id
                                tools=tools
                                has_next=has_next
                                expanded=expanded
                            />
                        }
                        .into_any(),
                        SpineNode::Milestone(tool) => {
                            let is_running_tool = tool.status == ToolRunStatus::Running;
                            if let Some(sub_ctx) = subagents
                                && let Some(seed) = parse_code_review_tool_seed(&tool)
                                && (is_running_tool || seed.review_group_id.is_some())
                            {
                                view! {
                                    <CodeReviewSpineCard
                                        seed=seed
                                        is_running_tool=is_running_tool
                                        has_next=has_next
                                        expanded=expanded
                                        ctx=sub_ctx
                                    />
                                }
                                .into_any()
                            } else if let Some(sub_ctx) = subagents
                                && let Some(subagent_id) = extract_spawned_subagent_id(&tool)
                            {
                                view! {
                                    <SpawnToolOrSubagentCard
                                        tool=tool
                                        subagent_id=subagent_id
                                        has_next=has_next
                                        expanded=expanded
                                        project_id=project_id
                                        project_root=project_root
                                        worktree_id=worktree_id
                                        on_open_task=on_open_task
                                        subagent_ctx=sub_ctx
                                    />
                                }
                                .into_any()
                            } else {
                                view! {
                                    <MilestoneToolRow
                                        tool=tool
                                        has_next=has_next
                                        expanded=expanded
                                        project_id=project_id
                                        project_root=project_root
                                        worktree_id=worktree_id
                                        on_open_task=on_open_task
                                    />
                                }
                                .into_any()
                            }
                        }
                        SpineNode::Approval {
                            target,
                            reason,
                            decision,
                        } => view! {
                            <ApprovalSpineRow
                                target=target
                                reason=reason
                                decision=decision
                                has_next=has_next
                            />
                        }
                        .into_any(),
                        SpineNode::Stopped { block_id, detail } => view! {
                            <StoppedSpineRow
                                block_id=block_id
                                detail=detail
                                has_next=has_next
                                recovery_ctx=recovery_ctx
                            />
                        }
                        .into_any(),
                        SpineNode::TurnError { block_id, message } => view! {
                            <TurnErrorSpineRow
                                block_id=block_id
                                message=message
                                has_next=has_next
                                recovery_ctx=recovery_ctx
                            />
                        }
                        .into_any(),
                        SpineNode::SkillInjection {
                            block_id,
                            phase,
                            items,
                        } => view! {
                            <SkillInjectionSpineRow
                                block_id=block_id
                                phase=phase
                                items=items
                                has_next=has_next
                                expanded=expanded
                            />
                        }
                        .into_any(),
                        SpineNode::SystemNotice {
                            block_id,
                            category,
                            source,
                            content,
                        } => view! {
                            <SystemNoticeSpineRow
                                block_id=block_id
                                category=category
                                source=source
                                content=content
                                has_next=has_next
                                expanded=expanded
                            />
                        }
                        .into_any(),
                    }
                })
                .collect_view()}
            {show_trailing_working.map(|show| {
                view! {
                    <Show when=move || show.get()>
                        <WorkingSpineRow run_status=run_status />
                    </Show>
                }
            })}
        </div>
    }
}

#[component]
fn SpawnToolOrSubagentCard(
    tool: ToolExecution,
    subagent_id: i64,
    has_next: Signal<bool>,
    expanded: RwSignal<HashSet<ExpandKey>>,
    project_id: Memo<String>,
    project_root: Memo<String>,
    worktree_id: Memo<Option<String>>,
    on_open_task: Callback<i64>,
    subagent_ctx: SubagentSpineContext,
) -> impl IntoView {
    let fallback_tool = StoredValue::new(tool);
    let has_subagent = Memo::new(move |_| {
        subagent_ctx
            .subagents
            .with(|list| find_subagent_by_id(list, subagent_id).is_some())
    });

    view! {
        <Show
            when=move || has_subagent.get()
            fallback=move || {
                view! {
                    <MilestoneToolRow
                        tool=fallback_tool.get_value()
                        has_next=has_next
                        expanded=expanded
                        project_id=project_id
                        project_root=project_root
                        worktree_id=worktree_id
                        on_open_task=on_open_task
                    />
                }
            }
        >
            <InlineSubagentCard
                subagent_id=subagent_id
                has_next=has_next
                ctx=subagent_ctx
            />
        </Show>
    }
}

#[component]
fn ApprovalSpineRow(
    target: String,
    reason: String,
    decision: Option<ApprovalOutcome>,
    has_next: Signal<bool>,
) -> impl IntoView {
    let (badge_text, badge_cls, node_cls) = match &decision {
        Some(outcome) if outcome.kind == ManagerApprovalDecisionKind::Approved => (
            if outcome.auto {
                "Auto-approved"
            } else {
                "Approved"
            },
            "h-5 px-2 rounded-[5px] bg-live-bg text-live text-[11px] font-medium inline-flex items-center whitespace-nowrap flex-none",
            "mt-[5px] w-6 h-6 rounded-full grid place-items-center bg-live-bg text-live shadow-[inset_0_0_0_1px_color-mix(in_oklch,var(--live)_28%,transparent)] flex-none",
        ),
        Some(outcome) if outcome.kind == ManagerApprovalDecisionKind::Denied => (
            "Denied",
            "h-5 px-2 rounded-[5px] bg-danger-bg text-danger-text text-[11px] font-medium inline-flex items-center whitespace-nowrap flex-none",
            "mt-[5px] w-6 h-6 rounded-full grid place-items-center bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] flex-none",
        ),
        _ => (
            "Approval requested",
            "h-5 px-2 rounded-[5px] bg-warn-bg text-warn text-[11px] font-medium inline-flex items-center whitespace-nowrap flex-none",
            "mt-[5px] w-6 h-6 rounded-full grid place-items-center bg-warn-bg text-warn shadow-[inset_0_0_0_1px_var(--border)] flex-none",
        ),
    };
    let decision_reason = decision.and_then(|outcome| outcome.reason);

    view! {
        <div class=move || spine_item_class(has_next.get())>
            <span class=node_cls aria-hidden="true">
                <IconShield class="!w-3.5 !h-3.5" />
            </span>
            <div class="min-w-0 rounded-[11px] bg-surface/70 shadow-[inset_0_0_0_1px_var(--border-strong)] px-3 py-2 flex flex-col gap-1">
                <div class="flex items-center gap-2 min-w-0">
                    <span class="font-mono text-[12px] font-medium text-text-strong truncate flex-1 min-w-0">
                        {target}
                    </span>
                    <span class=badge_cls>{badge_text}</span>
                </div>
                {(!reason.trim().is_empty()).then(|| view! {
                    <div class="text-[12.5px] text-text-muted">{reason}</div>
                })}
                {decision_reason.map(|note| view! {
                    <div class="text-[12px] text-text-muted">{note}</div>
                })}
            </div>
        </div>
    }
}

#[component]
fn RecoveryActionButtons(
    action: RecoveryActionState,
    on_recover: Callback<(i64, RecoverManagerTurnMode)>,
) -> impl IntoView {
    let target_block_id = action.target_block_id;
    let disabled = action.is_disabled();
    let retry_spinning = action.in_flight_mode == Some(RecoverManagerTurnMode::Retry);
    let resume_spinning = action.in_flight_mode == Some(RecoverManagerTurnMode::Resume);

    view! {
        <div class="flex flex-wrap items-center gap-1.5">
            <button
                type="button"
                disabled=disabled
                title="Retry this turn in a fresh session"
                class="h-7 px-2.5 rounded-[7px] inline-flex items-center gap-1.5 text-[12px] font-medium bg-surface text-text-strong shadow-[inset_0_0_0_1px_var(--border-strong)] hover:bg-hover cursor-pointer disabled:opacity-55 disabled:cursor-default transition-colors"
                on:click=move |event| {
                    event.stop_propagation();
                    on_recover.run((target_block_id, RecoverManagerTurnMode::Retry));
                }
            >
                {if retry_spinning {
                    view! { <Spinner class="!w-3 !h-3 flex-none" /> }.into_any()
                } else {
                    view! { <IconRefreshCw class="!w-3 h-3 flex-none" /> }.into_any()
                }}
                <span>"Retry"</span>
            </button>
            {action.can_resume.then(|| view! {
                <button
                    type="button"
                    disabled=disabled
                    title="Continue in the current session"
                    class="h-7 px-2.5 rounded-[7px] inline-flex items-center gap-1.5 text-[12px] font-medium bg-surface text-text-strong shadow-[inset_0_0_0_1px_var(--border-strong)] hover:bg-hover cursor-pointer disabled:opacity-55 disabled:cursor-default transition-colors"
                    on:click=move |event| {
                        event.stop_propagation();
                        on_recover.run((target_block_id, RecoverManagerTurnMode::Resume));
                    }
                >
                    {if resume_spinning {
                        view! { <Spinner class="!w-3 !h-3 flex-none" /> }.into_any()
                    } else {
                        view! { <IconPlay class="!w-3 h-3 flex-none" /> }.into_any()
                    }}
                    <span>"Resume"</span>
                </button>
            })}
        </div>
    }
}

#[component]
fn StoppedSpineRow(
    block_id: i64,
    detail: Option<String>,
    has_next: Signal<bool>,
    recovery_ctx: SpineRecoveryCtx,
) -> impl IntoView {
    let label = detail.filter(|text| !text.trim().is_empty()).map_or_else(
        || String::from("Stopped"),
        |text| format!("Stopped · {text}"),
    );
    let action_state = Memo::new(move |_| recovery_ctx.error_action(block_id));

    view! {
        <div class=move || spine_item_class(has_next.get())>
            <span
                class="mt-[5px] w-6 h-6 rounded-full grid place-items-center bg-hover text-text-muted shadow-[inset_0_0_0_1px_var(--border)] flex-none"
                aria-hidden="true"
            >
                <IconStop class="!w-2.5 !h-2.5 fill-current" />
            </span>
            <div class="min-h-[34px] flex flex-wrap items-center gap-2 text-[12.5px] font-medium text-text-muted min-w-0">
                <span>{label}</span>
                <span class="flex-1 h-px bg-divider min-w-[20px]"></span>
                {move || {
                    action_state.get().map(|action| view! {
                        <RecoveryActionButtons
                            action=action
                            on_recover=recovery_ctx.on_recover
                        />
                    })
                }}
            </div>
        </div>
    }
}

#[component]
fn TurnErrorSpineRow(
    block_id: i64,
    message: String,
    has_next: Signal<bool>,
    recovery_ctx: SpineRecoveryCtx,
) -> impl IntoView {
    let action_state = Memo::new(move |_| recovery_ctx.error_action(block_id));

    view! {
        <div class=move || spine_item_class(has_next.get())>
            <span
                class="mt-[5px] w-6 h-6 rounded-full grid place-items-center bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] flex-none"
                aria-hidden="true"
            >
                <IconAlertCircle class="!w-3.5 !h-3.5" />
            </span>
            <div class="min-w-0 rounded-[11px] bg-danger-bg shadow-[inset_0_0_0_1px_var(--danger-ring)] px-3 py-2 flex flex-col gap-1.5">
                <span class="text-[12.5px] font-semibold text-danger-text">"Turn error"</span>
                <span class="text-[12.5px] text-danger-text/90 [overflow-wrap:anywhere]">{message}</span>
                {move || {
                    action_state.get().map(|action| view! {
                        <div class="pt-1">
                            <RecoveryActionButtons
                                action=action
                                on_recover=recovery_ctx.on_recover
                            />
                        </div>
                    })
                }}
            </div>
        </div>
    }
}

pub(super) struct ToolOutcome {
    pub(super) status: ToolRunStatus,
    pub(super) output: String,
    pub(super) completed_at_ms: i64,
    task_id: Option<i64>,
    draft_path: Option<String>,
    status_label: Option<String>,
    description: Option<String>,
    quotes: Vec<String>,
}

pub(super) struct BlockOutcomeIndex {
    pub(super) results_by_block: HashMap<i64, ToolOutcome>,
    decisions_by_req: HashMap<i64, ApprovalOutcome>,
}

impl BlockOutcomeIndex {
    pub(super) fn from_blocks(blocks: &[ManagerBlockDto]) -> Self {
        let mut results_by_block = HashMap::new();
        let mut decisions_by_req = HashMap::new();
        for block in blocks {
            match &block.payload {
                ManagerBlockPayloadDto::ToolResult {
                    source_block_id,
                    content,
                    task_id,
                    draft_path,
                    status_label,
                    description,
                    quotes,
                    ..
                } => {
                    drop(results_by_block.insert(
                        *source_block_id,
                        ToolOutcome {
                            status: ToolRunStatus::Done,
                            output: content.clone(),
                            completed_at_ms: block.created_at,
                            task_id: *task_id,
                            draft_path: draft_path.clone(),
                            status_label: status_label.clone(),
                            description: description.clone(),
                            quotes: quotes.clone(),
                        },
                    ));
                }
                ManagerBlockPayloadDto::ToolError {
                    source_block_id,
                    message,
                    ..
                } => {
                    drop(results_by_block.insert(
                        *source_block_id,
                        ToolOutcome {
                            status: ToolRunStatus::Error,
                            output: message.clone(),
                            completed_at_ms: block.created_at,
                            task_id: None,
                            draft_path: None,
                            status_label: None,
                            description: None,
                            quotes: Vec::new(),
                        },
                    ));
                }
                ManagerBlockPayloadDto::ApprovalDecision {
                    for_block_id,
                    decision,
                    user_reason,
                    system_reason,
                    auto,
                } => {
                    let reason = user_reason.clone().or_else(|| system_reason.clone());
                    drop(decisions_by_req.insert(
                        *for_block_id,
                        ApprovalOutcome {
                            kind: *decision,
                            auto: *auto,
                            reason,
                        },
                    ));
                }
                _ => {}
            }
        }
        Self {
            results_by_block,
            decisions_by_req,
        }
    }
}

#[derive(Default)]
struct TurnBuilder {
    turns: Vec<TurnItem>,
    segments: Vec<AssistantSegment>,
    trace: Vec<RawTraceEntry>,
    active_key: String,
    seen_calls: HashSet<String>,
    stream_id_seq: i64,
    turn_anchor: i64,
    turn_thinking_ordinal: usize,
}

impl TurnBuilder {
    fn ensure_key(&mut self, candidate: String) {
        if self.active_key.is_empty() {
            self.active_key = candidate;
        }
    }

    fn next_thinking_id(&mut self) -> ThinkingStableId {
        let ordinal = self.turn_thinking_ordinal;
        self.turn_thinking_ordinal += 1;
        ThinkingStableId::TurnSlot {
            turn_anchor: self.turn_anchor,
            ordinal,
        }
    }

    fn flush_trace(&mut self) {
        if self.trace.is_empty() {
            return;
        }
        let grouped = group_trace_entries(std::mem::take(&mut self.trace));
        if !grouped.is_empty() {
            self.segments.push(AssistantSegment::Spine(grouped));
        }
    }

    fn flush_assistant(&mut self) {
        self.flush_trace();
        if !self.segments.is_empty() {
            let key = std::mem::take(&mut self.active_key);
            self.turns.push(TurnItem::Assistant {
                key,
                segments: std::mem::take(&mut self.segments),
            });
        }
        self.turn_thinking_ordinal = 0;
    }

    fn push_boundary(&mut self, anchor_block_id: i64, item: TurnItem) {
        self.flush_assistant();
        self.turn_anchor = anchor_block_id;
        self.turns.push(item);
    }

    fn push_user_attachment(
        &mut self,
        block_id: i64,
        prev_block_id: Option<i64>,
        attachment: AttachmentBlockDto,
        queued_from: Option<i64>,
    ) {
        self.flush_assistant();
        self.turn_anchor = block_id;
        if let Some(TurnItem::User {
            block_id: turn_block_id,
            attachments,
            has_text,
            queued_from: turn_queued_from,
            ..
        }) = self.turns.last_mut()
            && !*has_text
            && *turn_queued_from == queued_from
        {
            *turn_block_id = block_id;
            attachments.push(attachment);
            return;
        }
        self.turns.push(TurnItem::User {
            key: format!("u-{block_id}"),
            block_id,
            prev_block_id,
            branch_prev_block_id: prev_block_id,
            content: String::new(),
            attachments: vec![attachment],
            has_text: false,
            queued_from,
        });
    }

    fn push_user_text(
        &mut self,
        block_id: i64,
        prev_block_id: Option<i64>,
        content: String,
        queued_from: Option<i64>,
    ) {
        self.flush_assistant();
        self.turn_anchor = block_id;
        if let Some(TurnItem::User {
            block_id: turn_block_id,
            prev_block_id: turn_prev_block_id,
            content: turn_content,
            has_text,
            queued_from: turn_queued_from,
            ..
        }) = self.turns.last_mut()
            && !*has_text
            && *turn_queued_from == queued_from
        {
            *turn_block_id = block_id;
            *turn_prev_block_id = prev_block_id;
            *turn_content = content;
            *has_text = true;
            return;
        }
        self.turns.push(TurnItem::User {
            key: format!("u-{block_id}"),
            block_id,
            prev_block_id,
            branch_prev_block_id: prev_block_id,
            content,
            attachments: Vec::new(),
            has_text: true,
            queued_from,
        });
    }

    fn push_block(
        &mut self,
        block_idx: usize,
        block: &ManagerBlockDto,
        prev_block_id: Option<i64>,
        index: &BlockOutcomeIndex,
        liveness: &TurnLivenessWindow,
    ) {
        match classify_block_turn_role(&block.payload) {
            BlockTurnRole::TurnTrigger | BlockTurnRole::StandaloneBoundary => {
                if let Some(boundary) = boundary_turn_item(block) {
                    self.push_boundary(block.id, boundary);
                    return;
                }
                match &block.payload {
                    ManagerBlockPayloadDto::Attachment {
                        role: ManagerRole::User,
                        attachment,
                        queued_from,
                    } => {
                        self.push_user_attachment(
                            block.id,
                            prev_block_id,
                            attachment.clone(),
                            *queued_from,
                        );
                    }
                    ManagerBlockPayloadDto::Text {
                        role: ManagerRole::User,
                        content,
                        queued_from,
                    } => {
                        self.push_user_text(block.id, prev_block_id, content.clone(), *queued_from);
                    }
                    _ => {}
                }
            }
            BlockTurnRole::AssistantContinuation => {
                self.push_assistant_block(block_idx, block, index, liveness);
            }
        }
    }

    fn push_command_output(&mut self, block_id: i64, content: &str, is_error: bool) {
        let effective_content = if content.trim().is_empty() {
            if !is_error {
                return;
            }
            String::from("Command failed.")
        } else {
            content.to_owned()
        };
        self.ensure_key(format!("a-{block_id}"));
        self.flush_trace();
        self.segments.push(AssistantSegment::CommandOutput {
            content: effective_content,
            is_error,
        });
    }

    fn push_tool_call(
        &mut self,
        block_idx: usize,
        block: &ManagerBlockDto,
        index: &BlockOutcomeIndex,
        liveness: &TurnLivenessWindow,
    ) {
        let ManagerBlockPayloadDto::ToolCall {
            call_id,
            name,
            input,
            presentation,
            ..
        } = &block.payload
        else {
            return;
        };
        self.ensure_key(format!("a-{}", block.id));
        self.seen_calls.extend(std::iter::once(call_id.clone()));
        let outcome = index.results_by_block.get(&block.id);
        let allow_running = liveness.allows_running_tool(block_idx);
        let tool = build_tool_execution(
            block.id,
            call_id,
            name,
            input,
            presentation,
            outcome,
            allow_running,
        );
        self.trace.push(RawTraceEntry::Tool {
            tool,
            started_at_ms: block.created_at,
            ended_at_ms: outcome.map(|res| res.completed_at_ms),
        });
    }

    fn push_assistant_block(
        &mut self,
        block_idx: usize,
        block: &ManagerBlockDto,
        index: &BlockOutcomeIndex,
        liveness: &TurnLivenessWindow,
    ) {
        match &block.payload {
            ManagerBlockPayloadDto::Text {
                role: ManagerRole::Assistant,
                content,
                ..
            } => {
                self.ensure_key(format!("a-{}", block.id));
                self.flush_trace();
                if !content.is_empty() {
                    self.segments.push(AssistantSegment::Prose {
                        content: content.clone(),
                        streaming: false,
                    });
                }
            }
            ManagerBlockPayloadDto::Thinking { content } => {
                self.ensure_key(format!("a-{}", block.id));
                let id = self.next_thinking_id();
                self.trace.push(RawTraceEntry::Thinking(ThinkingStep {
                    id,
                    content: content.clone(),
                    streaming: false,
                    measured_duration_ms: None,
                }));
            }
            ManagerBlockPayloadDto::ToolCall { .. } => {
                self.push_tool_call(block_idx, block, index, liveness);
            }
            ManagerBlockPayloadDto::ApprovalRequest { target, reason, .. } => {
                self.ensure_key(format!("a-{}", block.id));
                self.trace.push(RawTraceEntry::Approval {
                    target: target.clone(),
                    reason: reason.clone(),
                    decision: index.decisions_by_req.get(&block.id).cloned(),
                });
            }
            ManagerBlockPayloadDto::Status {
                kind: ManagerStatusKind::Interrupted,
                detail,
            } => {
                self.ensure_key(format!("a-{}", block.id));
                self.trace.push(RawTraceEntry::Stopped {
                    block_id: block.id,
                    detail: detail.clone(),
                });
            }
            ManagerBlockPayloadDto::TurnError { message } => {
                self.ensure_key(format!("a-{}", block.id));
                self.trace.push(RawTraceEntry::TurnError {
                    block_id: block.id,
                    message: message.clone(),
                });
            }
            ManagerBlockPayloadDto::CommandOutput { content, is_error } => {
                self.push_command_output(block.id, content, *is_error);
            }
            ManagerBlockPayloadDto::SkillInjection { phase, items } => {
                self.ensure_key(format!("a-{}", block.id));
                self.trace.push(RawTraceEntry::SkillInjection {
                    block_id: block.id,
                    phase: *phase,
                    items: items.clone(),
                });
            }
            ManagerBlockPayloadDto::SystemNotice {
                category,
                source,
                content,
            } => {
                self.ensure_key(format!("a-{}", block.id));
                self.trace.push(RawTraceEntry::SystemNotice {
                    block_id: block.id,
                    category: *category,
                    source: source.clone(),
                    content: content.clone(),
                });
            }
            ManagerBlockPayloadDto::Text { .. }
            | ManagerBlockPayloadDto::Attachment { .. }
            | ManagerBlockPayloadDto::ToolResult { .. }
            | ManagerBlockPayloadDto::ToolError { .. }
            | ManagerBlockPayloadDto::ApprovalDecision { .. }
            | ManagerBlockPayloadDto::TurnRetry { .. }
            | ManagerBlockPayloadDto::Status { .. }
            | ManagerBlockPayloadDto::ModelSwitch { .. }
            | ManagerBlockPayloadDto::Compacted { .. }
            | ManagerBlockPayloadDto::ScheduledWake { .. }
            | ManagerBlockPayloadDto::BoardNotification { .. }
            | ManagerBlockPayloadDto::SubagentNotification { .. }
            | ManagerBlockPayloadDto::SlashCommand { .. }
            | ManagerBlockPayloadDto::SystemPrompt { .. }
            | ManagerBlockPayloadDto::Unknown => {}
        }
    }

    fn push_streaming_tail(
        &mut self,
        tail: &ManagerStreamingTailDto,
        tail_idx: usize,
        liveness: &TurnLivenessWindow,
    ) {
        self.stream_id_seq -= 1;
        let synthetic_id = self.stream_id_seq;
        self.ensure_key(format!("stream-{}", tail.stream_id));
        match &tail.kind {
            ManagerStreamKind::Thinking => {
                let id = self.next_thinking_id();
                self.trace.push(RawTraceEntry::Thinking(ThinkingStep {
                    id,
                    content: tail.content.clone(),
                    streaming: liveness.is_running,
                    measured_duration_ms: None,
                }));
            }
            ManagerStreamKind::ToolCall {
                call_id,
                name,
                presentation,
            } => {
                if !self.seen_calls.contains(call_id) {
                    let allow_running = liveness.allows_running_tool(tail_idx);
                    let tool = build_tool_execution(
                        synthetic_id,
                        call_id,
                        name,
                        &tail.content,
                        presentation.as_ref(),
                        None,
                        allow_running,
                    );
                    self.trace.push(RawTraceEntry::Tool {
                        tool,
                        started_at_ms: tail.updated_at,
                        ended_at_ms: None,
                    });
                }
            }
            ManagerStreamKind::Text => {
                self.flush_trace();
                if !tail.content.is_empty() {
                    self.segments.push(AssistantSegment::Prose {
                        content: tail.content.clone(),
                        streaming: liveness.is_running,
                    });
                }
            }
            ManagerStreamKind::Unknown => {}
        }
    }

    fn finish(mut self) -> Vec<TurnItem> {
        self.flush_assistant();
        self.turns
    }
}

fn boundary_turn_item(block: &ManagerBlockDto) -> Option<TurnItem> {
    match &block.payload {
        ManagerBlockPayloadDto::Compacted { reason } => Some(TurnItem::Compacted {
            key: format!("cp-{}", block.id),
            reason: reason.clone(),
        }),
        ManagerBlockPayloadDto::Status {
            kind: ManagerStatusKind::ScratchFolderRecreated,
            detail,
        } => Some(TurnItem::ScratchFolderRecreated {
            key: format!("sr-{}", block.id),
            detail: detail.clone(),
        }),
        ManagerBlockPayloadDto::ModelSwitch {
            from_harness,
            from_model,
            to_harness,
            to_model,
            compacted,
        } => Some(TurnItem::ModelSwitch {
            key: format!("ms-{}", block.id),
            from_harness: from_harness.clone(),
            from_model: from_model.clone(),
            to_harness: to_harness.clone(),
            to_model: to_model.clone(),
            compacted: *compacted,
        }),
        ManagerBlockPayloadDto::ScheduledWake {
            schedule_id,
            label,
            prompt,
            fired_at,
        } => Some(TurnItem::ScheduledWake {
            key: format!("sw-{}", block.id),
            schedule_id: *schedule_id,
            label: label.clone(),
            prompt: prompt.clone(),
            fired_at: *fired_at,
        }),
        ManagerBlockPayloadDto::BoardNotification {
            from_cursor,
            to_cursor,
            event_count,
            markdown,
            delivered_at,
        } => Some(TurnItem::BoardNotification {
            key: format!("bn-{}", block.id),
            from_cursor: *from_cursor,
            to_cursor: *to_cursor,
            event_count: *event_count,
            markdown: markdown.clone(),
            delivered_at: *delivered_at,
        }),
        ManagerBlockPayloadDto::SubagentNotification {
            subagent_id,
            role,
            status,
            summary,
            notified_at,
        } => Some(TurnItem::SubagentNotification {
            key: format!("sn-{}", block.id),
            subagent_id: *subagent_id,
            role: role.clone(),
            status: *status,
            summary: summary.clone(),
            notified_at: *notified_at,
        }),
        ManagerBlockPayloadDto::SlashCommand {
            name,
            args,
            harness,
        } => Some(TurnItem::SlashCommand {
            key: format!("sc-{}", block.id),
            name: name.clone(),
            args: args.clone(),
            harness: harness.clone(),
        }),
        _ => None,
    }
}

pub(super) fn is_turn_boundary_block(payload: &ManagerBlockPayloadDto) -> bool {
    is_turn_trigger_payload(payload)
}

fn build_tool_execution(
    block_id: i64,
    call_id: &str,
    name: &str,
    input: &str,
    presentation: &beamshift_contracts::ManagerToolPresentationDto,
    outcome: Option<&ToolOutcome>,
    allow_running: bool,
) -> ToolExecution {
    match outcome {
        Some(result) if result.status == ToolRunStatus::Error => ToolExecution {
            block_id,
            call_id: call_id.to_owned(),
            kind: presentation.kind,
            name: name.to_owned(),
            label: presentation.label.clone(),
            summary: presentation.summary.clone(),
            input: input.to_owned(),
            output: Some(result.output.clone()),
            status: ToolRunStatus::Error,
            task_id: None,
            draft_id: None,
            draft_kind: None,
            draft_path: None,
            status_label: None,
            description: None,
            quotes: Vec::new(),
        },
        Some(result) => ToolExecution {
            block_id,
            call_id: call_id.to_owned(),
            kind: presentation.kind,
            name: name.to_owned(),
            label: presentation.label.clone(),
            summary: presentation.summary.clone(),
            input: input.to_owned(),
            output: Some(result.output.clone()),
            status: result.status,
            task_id: result.task_id.or(presentation.task_id),
            draft_id: presentation.draft_id,
            draft_kind: presentation.draft_kind,
            draft_path: result
                .draft_path
                .clone()
                .or_else(|| presentation.draft_path.clone()),
            status_label: result
                .status_label
                .clone()
                .or_else(|| presentation.status_label.clone()),
            description: result
                .description
                .clone()
                .or_else(|| presentation.description.clone()),
            quotes: if result.quotes.is_empty() {
                presentation.quotes.clone()
            } else {
                result.quotes.clone()
            },
        },
        None => ToolExecution {
            block_id,
            call_id: call_id.to_owned(),
            kind: presentation.kind,
            name: name.to_owned(),
            label: presentation.label.clone(),
            summary: presentation.summary.clone(),
            input: input.to_owned(),
            output: None,
            status: if allow_running {
                ToolRunStatus::Running
            } else {
                ToolRunStatus::Error
            },
            task_id: presentation.task_id,
            draft_id: presentation.draft_id,
            draft_kind: presentation.draft_kind,
            draft_path: presentation.draft_path.clone(),
            status_label: presentation.status_label.clone(),
            description: presentation.description.clone(),
            quotes: presentation.quotes.clone(),
        },
    }
}

struct TurnLivenessWindow {
    is_running: bool,
    active_turn_start: usize,
    last_terminal_idx: Option<usize>,
    last_assistant_text_idx: Option<usize>,
    has_streaming_text: bool,
}

impl TurnLivenessWindow {
    fn from_turn(
        blocks: &[ManagerBlockDto],
        streaming_tails: &[ManagerStreamingTailDto],
        is_running: bool,
    ) -> Self {
        let active_turn_start = blocks
            .iter()
            .rposition(|block| is_turn_boundary_block(&block.payload))
            .unwrap_or(0);
        if !is_running {
            return Self {
                is_running: false,
                active_turn_start,
                last_terminal_idx: None,
                last_assistant_text_idx: None,
                has_streaming_text: false,
            };
        }
        let mut last_terminal_idx = None;
        let mut last_assistant_text_idx = None;
        for (idx, block) in blocks.iter().enumerate().skip(active_turn_start) {
            match &block.payload {
                ManagerBlockPayloadDto::Status {
                    kind: ManagerStatusKind::Interrupted,
                    ..
                }
                | ManagerBlockPayloadDto::TurnError { .. } => {
                    last_terminal_idx = Some(idx);
                }
                ManagerBlockPayloadDto::Text {
                    role: ManagerRole::Assistant,
                    ..
                }
                | ManagerBlockPayloadDto::CommandOutput { .. } => {
                    last_assistant_text_idx = Some(idx);
                }
                _ => {}
            }
        }
        let has_streaming_text = streaming_tails
            .iter()
            .any(|tail| matches!(tail.kind, ManagerStreamKind::Text));
        Self {
            is_running: true,
            active_turn_start,
            last_terminal_idx,
            last_assistant_text_idx,
            has_streaming_text,
        }
    }

    fn allows_running_tool(&self, idx: usize) -> bool {
        self.is_running
            && idx >= self.active_turn_start
            && self.last_terminal_idx.is_none_or(|last| last <= idx)
            && !self.has_streaming_text
            && self.last_assistant_text_idx.is_none_or(|last| last <= idx)
    }
}

fn build_turns_with_running(
    blocks: &[ManagerBlockDto],
    streaming_tails: &[ManagerStreamingTailDto],
    is_running: bool,
) -> Vec<TurnItem> {
    let index = BlockOutcomeIndex::from_blocks(blocks);
    let liveness = TurnLivenessWindow::from_turn(blocks, streaming_tails, is_running);
    let mut builder = TurnBuilder::default();
    let mut prev_visible_block_id: Option<i64> = None;
    for (idx, block) in blocks.iter().enumerate() {
        builder.push_block(idx, block, prev_visible_block_id, &index, &liveness);
        if !matches!(block.payload, ManagerBlockPayloadDto::ModelSwitch { .. }) {
            prev_visible_block_id = Some(block.id);
        }
    }
    if is_running {
        let tail_idx = blocks.len();
        for tail in streaming_tails {
            builder.push_streaming_tail(tail, tail_idx, &liveness);
        }
    }
    builder.finish()
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{
        DraftKindWire, HarnessId, ManagerBlockDto, ManagerBlockPayloadDto, ManagerCompactionReason,
        ManagerRole, ManagerStatusKind, ManagerStreamKind, ManagerStreamingTailDto,
        ManagerToolKind, ManagerToolPresentationDto,
    };

    use super::{
        AssistantSegment, SpineNode, TurnItem, build_turns_with_running, final_copy_target,
        format_compaction_reason, format_model_switch_labels, segment_has_active_indicator,
    };

    fn build_turns(
        blocks: &[ManagerBlockDto],
        streaming_tails: &[ManagerStreamingTailDto],
    ) -> Vec<TurnItem> {
        build_turns_with_running(blocks, streaming_tails, true)
    }
    use crate::manager::chain_summary::CollapsibleToolKind;
    use crate::manager::tool_view::{
        ChainStableId, ExpandKey, ThinkingStableId, ToolRunStatus, ToolStableId,
    };

    fn presentation(
        kind: ManagerToolKind,
        label: &str,
        summary: &str,
    ) -> ManagerToolPresentationDto {
        ManagerToolPresentationDto {
            kind,
            label: label.to_owned(),
            summary: summary.to_owned(),
            task_id: None,
            draft_id: None,
            draft_kind: None,
            draft_path: None,
            status_label: None,
            description: None,
            quotes: Vec::new(),
        }
    }

    #[test]
    fn groups_consecutive_explores_and_live_streaming_explore_tail_together()
    -> Result<(), &'static str> {
        let blocks = vec![
            ManagerBlockDto {
                id: 1,
                created_at: 1,
                payload: ManagerBlockPayloadDto::ToolCall {
                    call_id: String::from("c1"),
                    name: String::from("read_file"),
                    input: String::from(r#"{"Path":"/project/TODO.md"}"#),
                    interactive: false,
                    presentation: presentation(ManagerToolKind::FileRead, "TODO.md", "TODO.md"),
                },
            },
            ManagerBlockDto {
                id: 2,
                created_at: 2,
                payload: ManagerBlockPayloadDto::ToolResult {
                    call_id: String::from("c1"),
                    source_block_id: 1,
                    content: String::from("todo contents"),
                    render_version: 1,
                    task_id: None,
                    draft_path: None,
                    status_label: None,
                    description: None,
                    quotes: Vec::new(),
                },
            },
        ];
        let tails = vec![ManagerStreamingTailDto {
            stream_id: String::from("s1"),
            kind: ManagerStreamKind::ToolCall {
                call_id: String::from("c2"),
                name: String::from("board_get_overview"),
                presentation: Box::new(presentation(
                    ManagerToolKind::BoardRead,
                    "Board overview",
                    "Board overview",
                )),
            },
            content: String::from("{}"),
            updated_at: 3,
        }];

        let turns = build_turns(&blocks, &tails);
        let [TurnItem::Assistant { segments, .. }] = turns.as_slice() else {
            return Err("expected single assistant turn");
        };
        let [AssistantSegment::Spine(nodes)] = segments.as_slice() else {
            return Err("expected single spine segment");
        };
        let [SpineNode::ToolChain { id, tools }] = nodes.as_slice() else {
            return Err("expected single tool chain");
        };
        assert_eq!(*id, ToolStableId::Call(String::from("c1")));
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].tool.status, ToolRunStatus::Done);
        assert_eq!(tools[1].tool.status, ToolRunStatus::Running);
        assert_eq!(tools[1].kind, CollapsibleToolKind::BoardRead);
        Ok(())
    }

    #[test]
    fn exploration_group_collapse_key_stays_stable_when_streaming_tool_persists()
    -> Result<(), &'static str> {
        let streaming = build_turns(
            &[],
            &[ManagerStreamingTailDto {
                stream_id: String::from("s1"),
                kind: ManagerStreamKind::ToolCall {
                    call_id: String::from("call-stable"),
                    name: String::from("run_command"),
                    presentation: Box::new(presentation(
                        ManagerToolKind::Command,
                        "git status",
                        "git status",
                    )),
                },
                content: String::from(r#"{"CommandLine":"git status"}"#),
                updated_at: 1,
            }],
        );
        let persisted = build_turns(
            &[ManagerBlockDto {
                id: 99,
                created_at: 2,
                payload: ManagerBlockPayloadDto::ToolCall {
                    call_id: String::from("call-stable"),
                    name: String::from("run_command"),
                    input: String::from(r#"{"CommandLine":"git status"}"#),
                    interactive: false,
                    presentation: presentation(
                        ManagerToolKind::Command,
                        "git status",
                        "git status",
                    ),
                },
            }],
            &[],
        );

        let [
            TurnItem::Assistant {
                segments: s_seg, ..
            },
        ] = streaming.as_slice()
        else {
            return Err("expected streaming assistant turn");
        };
        let [AssistantSegment::Spine(s_nodes)] = s_seg.as_slice() else {
            return Err("expected streaming spine");
        };
        let [SpineNode::Tool(stream_tool)] = s_nodes.as_slice() else {
            return Err("expected streaming standalone tool");
        };
        let stream_id = stream_tool.stable_id();

        let [
            TurnItem::Assistant {
                segments: p_seg, ..
            },
        ] = persisted.as_slice()
        else {
            return Err("expected persisted assistant turn");
        };
        let [AssistantSegment::Spine(p_nodes)] = p_seg.as_slice() else {
            return Err("expected persisted spine");
        };
        let [SpineNode::Tool(persisted_tool)] = p_nodes.as_slice() else {
            return Err("expected persisted standalone tool");
        };
        let persisted_id = persisted_tool.stable_id();

        assert_eq!(stream_id, persisted_id);
        assert_eq!(stream_id, ToolStableId::Call(String::from("call-stable")));

        let grown = build_turns(
            &[ManagerBlockDto {
                id: 99,
                created_at: 2,
                payload: ManagerBlockPayloadDto::ToolCall {
                    call_id: String::from("call-stable"),
                    name: String::from("run_command"),
                    input: String::from(r#"{"CommandLine":"git status"}"#),
                    interactive: false,
                    presentation: presentation(
                        ManagerToolKind::Command,
                        "git status",
                        "git status",
                    ),
                },
            }],
            &[ManagerStreamingTailDto {
                stream_id: String::from("s2"),
                kind: ManagerStreamKind::ToolCall {
                    call_id: String::from("call-second"),
                    name: String::from("run_command"),
                    presentation: Box::new(presentation(
                        ManagerToolKind::Command,
                        "git diff",
                        "git diff",
                    )),
                },
                content: String::from(r#"{"CommandLine":"git diff"}"#),
                updated_at: 3,
            }],
        );
        let [
            TurnItem::Assistant {
                segments: g_seg, ..
            },
        ] = grown.as_slice()
        else {
            return Err("expected grown assistant turn");
        };
        let [AssistantSegment::Spine(g_nodes)] = g_seg.as_slice() else {
            return Err("expected grown spine");
        };
        let [
            SpineNode::ToolChain {
                id: grown_id,
                tools,
            },
        ] = g_nodes.as_slice()
        else {
            return Err("expected grown tool chain");
        };
        assert_eq!(*grown_id, stream_id);
        assert_eq!(tools.len(), 2);
        Ok(())
    }

    #[test]
    fn milestone_splits_consecutive_exploration_groups_and_think_renders_as_thinking()
    -> Result<(), &'static str> {
        let blocks = vec![
            ManagerBlockDto {
                id: 10,
                created_at: 1,
                payload: ManagerBlockPayloadDto::ToolCall {
                    call_id: String::from("c1"),
                    name: String::from("read_file"),
                    input: String::new(),
                    interactive: false,
                    presentation: presentation(ManagerToolKind::FileRead, "TODO.md", "TODO.md"),
                },
            },
            ManagerBlockDto {
                id: 11,
                created_at: 2,
                payload: ManagerBlockPayloadDto::ToolCall {
                    call_id: String::from("c2"),
                    name: String::from("board_create_task"),
                    input: String::new(),
                    interactive: false,
                    presentation: presentation(
                        ManagerToolKind::BoardWrite,
                        "Created #396",
                        "Polish tool groups",
                    ),
                },
            },
            ManagerBlockDto {
                id: 12,
                created_at: 3,
                payload: ManagerBlockPayloadDto::ToolCall {
                    call_id: String::from("c3"),
                    name: String::from("think"),
                    input: String::new(),
                    interactive: false,
                    presentation: presentation(
                        ManagerToolKind::Think,
                        "Thought",
                        "Check git log next",
                    ),
                },
            },
            ManagerBlockDto {
                id: 13,
                created_at: 4,
                payload: ManagerBlockPayloadDto::ToolCall {
                    call_id: String::from("c4"),
                    name: String::from("run_command"),
                    input: String::new(),
                    interactive: false,
                    presentation: presentation(
                        ManagerToolKind::Command,
                        "git status",
                        "git status",
                    ),
                },
            },
        ];

        let turns = build_turns(&blocks, &[]);
        let [TurnItem::Assistant { segments, .. }] = turns.as_slice() else {
            return Err("expected single assistant turn");
        };
        let [AssistantSegment::Spine(nodes)] = segments.as_slice() else {
            return Err("expected single spine segment");
        };
        assert!(matches!(
            nodes.as_slice(),
            [
                SpineNode::Tool(_),
                SpineNode::Milestone(_),
                SpineNode::Thinking(step),
                SpineNode::Tool(_),
            ] if step.content == "Check git log next"
        ));
        Ok(())
    }

    #[test]
    fn build_turns_splits_chains_on_prose_and_errors_and_groups_interleaved_activity()
    -> Result<(), &'static str> {
        let blocks = vec![
            ManagerBlockDto {
                id: 1,
                created_at: 1_700_000_000_000,
                payload: ManagerBlockPayloadDto::Thinking {
                    content: String::from("First thought"),
                },
            },
            ManagerBlockDto {
                id: 2,
                created_at: 1_700_000_015_000,
                payload: ManagerBlockPayloadDto::Thinking {
                    content: String::from("Second thought"),
                },
            },
            ManagerBlockDto {
                id: 3,
                created_at: 1_700_000_020_000,
                payload: ManagerBlockPayloadDto::ToolCall {
                    call_id: String::from("e1"),
                    name: String::from("edit_file"),
                    input: String::new(),
                    interactive: false,
                    presentation: presentation(ManagerToolKind::Edit, "a.rs", "a.rs"),
                },
            },
            ManagerBlockDto {
                id: 9,
                created_at: 1_700_000_020_500,
                payload: ManagerBlockPayloadDto::ToolResult {
                    call_id: String::from("e1"),
                    source_block_id: 3,
                    content: String::from("ok"),
                    render_version: 1,
                    task_id: None,
                    draft_path: None,
                    status_label: None,
                    description: None,
                    quotes: Vec::new(),
                },
            },
            ManagerBlockDto {
                id: 4,
                created_at: 1_700_000_021_000,
                payload: ManagerBlockPayloadDto::ToolCall {
                    call_id: String::from("e2"),
                    name: String::from("edit_file"),
                    input: String::new(),
                    interactive: false,
                    presentation: presentation(ManagerToolKind::Edit, "b.rs", "b.rs"),
                },
            },
            ManagerBlockDto {
                id: 10,
                created_at: 1_700_000_021_500,
                payload: ManagerBlockPayloadDto::ToolResult {
                    call_id: String::from("e2"),
                    source_block_id: 4,
                    content: String::from("ok"),
                    render_version: 1,
                    task_id: None,
                    draft_path: None,
                    status_label: None,
                    description: None,
                    quotes: Vec::new(),
                },
            },
            ManagerBlockDto {
                id: 5,
                created_at: 1_700_000_022_000,
                payload: ManagerBlockPayloadDto::ToolCall {
                    call_id: String::from("cmd-fail"),
                    name: String::from("run_command"),
                    input: String::new(),
                    interactive: false,
                    presentation: presentation(
                        ManagerToolKind::Command,
                        "cargo test",
                        "cargo test",
                    ),
                },
            },
            ManagerBlockDto {
                id: 6,
                created_at: 1_700_000_023_000,
                payload: ManagerBlockPayloadDto::ToolError {
                    call_id: String::from("cmd-fail"),
                    source_block_id: 5,
                    message: String::from("test failed"),
                },
            },
            ManagerBlockDto {
                id: 7,
                created_at: 1_700_000_024_000,
                payload: ManagerBlockPayloadDto::Text {
                    role: ManagerRole::Assistant,
                    content: String::from("Found the failure."),
                    queued_from: None,
                },
            },
            ManagerBlockDto {
                id: 8,
                created_at: 1_700_000_025_000,
                payload: ManagerBlockPayloadDto::Thinking {
                    content: String::from("Re-running checks"),
                },
            },
        ];
        let tails = vec![ManagerStreamingTailDto {
            stream_id: String::from("tail-think"),
            kind: ManagerStreamKind::Thinking,
            content: String::from("Verifying fix"),
            updated_at: 1_700_000_037_000,
        }];

        let turns = build_turns(&blocks, &tails);
        let [TurnItem::Assistant { segments, .. }] = turns.as_slice() else {
            return Err("expected single assistant turn");
        };
        let [
            AssistantSegment::Spine(before_prose),
            AssistantSegment::Prose { content, .. },
            AssistantSegment::Spine(after_prose),
        ] = segments.as_slice()
        else {
            return Err("expected spine, prose, spine segments");
        };
        assert_eq!(content, "Found the failure.");
        let [
            SpineNode::ActivityChain {
                id: activity_id,
                items,
            },
            SpineNode::Milestone(failed_cmd),
        ] = before_prose.as_slice()
        else {
            return Err("expected activity chain and failed milestone before prose");
        };
        assert_eq!(
            *activity_id,
            ChainStableId::Thinking(ThinkingStableId::TurnSlot {
                turn_anchor: 0,
                ordinal: 0,
            })
        );
        assert_eq!(items.len(), 4);
        assert_eq!(failed_cmd.status, ToolRunStatus::Error);

        let [
            SpineNode::ThinkingChain {
                id: second_think_id,
                steps: live_steps,
            },
        ] = after_prose.as_slice()
        else {
            return Err("expected live thinking chain after prose");
        };
        assert_eq!(
            *second_think_id,
            ThinkingStableId::TurnSlot {
                turn_anchor: 0,
                ordinal: 2,
            }
        );
        assert_eq!(live_steps.len(), 2);
        assert_eq!(live_steps[0].measured_duration_ms, None);
        assert_eq!(live_steps[1].measured_duration_ms, None);
        assert!(live_steps[1].streaming);
        Ok(())
    }

    #[test]
    fn streaming_thinking_and_think_tool_keep_identical_expand_keys_when_persisted()
    -> Result<(), &'static str> {
        let user_block = ManagerBlockDto {
            id: 50,
            created_at: 1_000,
            payload: ManagerBlockPayloadDto::Text {
                role: ManagerRole::User,
                content: String::from("Investigate the issue"),
                queued_from: None,
            },
        };
        let persisted_first_thought = ManagerBlockDto {
            id: 51,
            created_at: 2_000,
            payload: ManagerBlockPayloadDto::Thinking {
                content: String::from("First thought"),
            },
        };

        let while_streaming = build_turns(
            &[user_block.clone(), persisted_first_thought.clone()],
            &[ManagerStreamingTailDto {
                stream_id: String::from("ephemeral-stream-99"),
                kind: ManagerStreamKind::Thinking,
                content: String::from("Second thought streaming"),
                updated_at: 3_000,
            }],
        );
        let after_persisted = build_turns(
            &[
                user_block.clone(),
                persisted_first_thought,
                ManagerBlockDto {
                    id: 52,
                    created_at: 4_000,
                    payload: ManagerBlockPayloadDto::Thinking {
                        content: String::from("Second thought final"),
                    },
                },
            ],
            &[],
        );

        let extract_second_step_key = |turns: &[TurnItem]| -> Result<ExpandKey, &'static str> {
            let [TurnItem::User { .. }, TurnItem::Assistant { segments, .. }] = turns else {
                return Err("expected user + assistant turns");
            };
            let [AssistantSegment::Spine(nodes)] = segments.as_slice() else {
                return Err("expected single spine segment");
            };
            let [SpineNode::ThinkingChain { steps, .. }] = nodes.as_slice() else {
                return Err("expected thinking chain");
            };
            Ok(ExpandKey::ThinkingStep(steps[1].id.clone()))
        };

        let streaming_key = extract_second_step_key(&while_streaming)?;
        let persisted_key = extract_second_step_key(&after_persisted)?;
        assert_eq!(streaming_key, persisted_key);
        assert_eq!(
            streaming_key,
            ExpandKey::ThinkingStep(ThinkingStableId::TurnSlot {
                turn_anchor: 50,
                ordinal: 1,
            })
        );

        let think_streaming = build_turns(
            std::slice::from_ref(&user_block),
            &[ManagerStreamingTailDto {
                stream_id: String::from("stream-think-tool"),
                kind: ManagerStreamKind::ToolCall {
                    call_id: String::from("call-think-1"),
                    name: String::from("think"),
                    presentation: Box::new(presentation(
                        ManagerToolKind::Think,
                        "Thought",
                        "Checking invariants",
                    )),
                },
                content: String::from(r#"{"thought":"Checking invariants"}"#),
                updated_at: 5_000,
            }],
        );
        let think_persisted = build_turns(
            &[
                user_block,
                ManagerBlockDto {
                    id: 60,
                    created_at: 5_000,
                    payload: ManagerBlockPayloadDto::ToolCall {
                        call_id: String::from("call-think-1"),
                        name: String::from("think"),
                        input: String::from(r#"{"thought":"Checking invariants"}"#),
                        interactive: false,
                        presentation: presentation(
                            ManagerToolKind::Think,
                            "Thought",
                            "Checking invariants",
                        ),
                    },
                },
                ManagerBlockDto {
                    id: 61,
                    created_at: 7_400,
                    payload: ManagerBlockPayloadDto::ToolResult {
                        call_id: String::from("call-think-1"),
                        source_block_id: 60,
                        content: String::from("Checking invariants"),
                        render_version: 1,
                        task_id: None,
                        draft_path: None,
                        status_label: None,
                        description: None,
                        quotes: Vec::new(),
                    },
                },
            ],
            &[],
        );

        let extract_think_step =
            |turns: &[TurnItem]| -> Result<(ExpandKey, Option<u64>), &'static str> {
                let [TurnItem::User { .. }, TurnItem::Assistant { segments, .. }] = turns else {
                    return Err("expected user + assistant turns");
                };
                let [AssistantSegment::Spine(nodes)] = segments.as_slice() else {
                    return Err("expected single spine segment");
                };
                let [SpineNode::Thinking(step)] = nodes.as_slice() else {
                    return Err("expected standalone thinking node");
                };
                Ok((
                    ExpandKey::ThinkingStep(step.id.clone()),
                    step.measured_duration_ms,
                ))
            };

        let (think_stream_key, think_stream_dur) = extract_think_step(&think_streaming)?;
        let (think_done_key, think_done_dur) = extract_think_step(&think_persisted)?;
        assert_eq!(think_stream_key, think_done_key);
        assert_eq!(
            think_stream_key,
            ExpandKey::ThinkingStep(ThinkingStableId::Tool(ToolStableId::Call(String::from(
                "call-think-1"
            ))))
        );
        assert_eq!(think_stream_dur, None);
        assert_eq!(think_done_dur, Some(2_400));
        Ok(())
    }

    #[derive(Debug)]
    enum SpineTestError {
        InvalidHarness(beamshift_contracts::InvalidHarnessId),
        UnexpectedTurn(&'static str),
    }

    impl std::fmt::Display for SpineTestError {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::InvalidHarness(err) => err.fmt(formatter),
                Self::UnexpectedTurn(message) => formatter.write_str(message),
            }
        }
    }

    impl std::error::Error for SpineTestError {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            match self {
                Self::InvalidHarness(err) => Some(err),
                Self::UnexpectedTurn(_) => None,
            }
        }
    }

    impl From<beamshift_contracts::InvalidHarnessId> for SpineTestError {
        fn from(err: beamshift_contracts::InvalidHarnessId) -> Self {
            Self::InvalidHarness(err)
        }
    }

    #[test]
    fn model_switch_and_compacted_split_turns_while_interrupted_stays_on_spine()
    -> Result<(), SpineTestError> {
        let blocks = vec![
            ManagerBlockDto {
                id: 1,
                created_at: 1,
                payload: ManagerBlockPayloadDto::ToolCall {
                    call_id: String::from("c1"),
                    name: String::from("read_file"),
                    input: String::new(),
                    interactive: false,
                    presentation: presentation(ManagerToolKind::FileRead, "a.rs", "a.rs"),
                },
            },
            ManagerBlockDto {
                id: 2,
                created_at: 2,
                payload: ManagerBlockPayloadDto::Compacted {
                    reason: ManagerCompactionReason::Automatic,
                },
            },
            ManagerBlockDto {
                id: 3,
                created_at: 3,
                payload: ManagerBlockPayloadDto::ToolCall {
                    call_id: String::from("c2"),
                    name: String::from("read_file"),
                    input: String::new(),
                    interactive: false,
                    presentation: presentation(ManagerToolKind::FileRead, "b.rs", "b.rs"),
                },
            },
            ManagerBlockDto {
                id: 4,
                created_at: 4,
                payload: ManagerBlockPayloadDto::Status {
                    kind: ManagerStatusKind::Interrupted,
                    detail: None,
                },
            },
            ManagerBlockDto {
                id: 5,
                created_at: 5,
                payload: ManagerBlockPayloadDto::ModelSwitch {
                    from_harness: Some(HarnessId::parse("cc")?),
                    from_model: Some(String::from("Alpha Pro")),
                    to_harness: HarnessId::parse("agy")?,
                    to_model: String::from("Beta Fast"),
                    compacted: true,
                },
            },
        ];

        let turns = build_turns(&blocks, &[]);
        assert_eq!(turns.len(), 4);
        assert!(matches!(turns[0], TurnItem::Assistant { .. }));
        assert_eq!(
            turns[1],
            TurnItem::Compacted {
                key: String::from("cp-2"),
                reason: ManagerCompactionReason::Automatic,
            }
        );
        let TurnItem::Assistant { segments, .. } = &turns[2] else {
            return Err(SpineTestError::UnexpectedTurn(
                "expected second assistant turn after compaction",
            ));
        };
        let [AssistantSegment::Spine(nodes)] = segments.as_slice() else {
            return Err(SpineTestError::UnexpectedTurn("expected spine segment"));
        };
        assert!(matches!(
            nodes.as_slice(),
            [SpineNode::Milestone(tool), SpineNode::Stopped { detail: None, .. }]
                if tool.status == ToolRunStatus::Error
        ));
        assert_eq!(
            turns[3],
            TurnItem::ModelSwitch {
                key: String::from("ms-5"),
                from_harness: Some(HarnessId::parse("cc")?),
                from_model: Some(String::from("Alpha Pro")),
                to_harness: HarnessId::parse("agy")?,
                to_model: String::from("Beta Fast"),
                compacted: true,
            }
        );
        Ok(())
    }

    #[test]
    fn user_after_model_switch_uses_preceding_visible_block_id_for_edit_fork()
    -> Result<(), SpineTestError> {
        let blocks = vec![
            ManagerBlockDto {
                id: 10,
                created_at: 1,
                payload: ManagerBlockPayloadDto::Text {
                    role: ManagerRole::User,
                    content: String::from("first"),
                    queued_from: None,
                },
            },
            ManagerBlockDto {
                id: 11,
                created_at: 2,
                payload: ManagerBlockPayloadDto::Text {
                    role: ManagerRole::Assistant,
                    content: String::from("reply"),
                    queued_from: None,
                },
            },
            ManagerBlockDto {
                id: 12,
                created_at: 3,
                payload: ManagerBlockPayloadDto::ModelSwitch {
                    from_harness: Some(HarnessId::parse("cc")?),
                    from_model: Some(String::from("Alpha Pro")),
                    to_harness: HarnessId::parse("agy")?,
                    to_model: String::from("Beta Fast"),
                    compacted: false,
                },
            },
            ManagerBlockDto {
                id: 13,
                created_at: 4,
                payload: ManagerBlockPayloadDto::Text {
                    role: ManagerRole::User,
                    content: String::from("second"),
                    queued_from: None,
                },
            },
        ];

        let turns = build_turns(&blocks, &[]);
        let Some(TurnItem::User {
            block_id,
            prev_block_id,
            ..
        }) = turns.get(3)
        else {
            return Err(SpineTestError::UnexpectedTurn(
                "expected user turn after model switch",
            ));
        };
        assert_eq!(*block_id, 13);
        assert_eq!(*prev_block_id, Some(11));

        let leading_switch = build_turns(&blocks[2..], &[]);
        let Some(TurnItem::User { prev_block_id, .. }) = leading_switch.get(1) else {
            return Err(SpineTestError::UnexpectedTurn(
                "expected user turn after leading model switch",
            ));
        };
        assert_eq!(*prev_block_id, None);
        Ok(())
    }

    fn test_harness_name(id: &HarnessId) -> String {
        match id.as_str() {
            "cc" => String::from("Claude Code"),
            "pi" => String::from("Pi"),
            "agy" => String::from("Antigravity"),
            other => other.to_owned(),
        }
    }

    #[test]
    fn format_compaction_reason_formats_typed_variants() -> Result<(), SpineTestError> {
        let pi = HarnessId::parse("pi")?;
        let removed = HarnessId::parse("legacy")?;
        assert_eq!(
            format_compaction_reason(&ManagerCompactionReason::Automatic, test_harness_name),
            Some(String::from("Automatic"))
        );
        assert_eq!(
            format_compaction_reason(&ManagerCompactionReason::Manual, test_harness_name),
            Some(String::from("Manual"))
        );
        assert_eq!(
            format_compaction_reason(
                &ManagerCompactionReason::Handoff { from_harness: pi },
                test_harness_name
            ),
            Some(String::from("Handed off from Pi"))
        );
        assert_eq!(
            format_compaction_reason(
                &ManagerCompactionReason::Handoff {
                    from_harness: removed,
                },
                test_harness_name
            ),
            Some(String::from("Handed off from legacy"))
        );
        assert_eq!(
            format_compaction_reason(&ManagerCompactionReason::Unknown, test_harness_name),
            None
        );
        Ok(())
    }

    #[test]
    fn format_model_switch_labels_disambiguates_same_model_name_across_harnesses()
    -> Result<(), SpineTestError> {
        let cc = HarnessId::parse("cc")?;
        let agy = HarnessId::parse("agy")?;
        let pi = HarnessId::parse("pi")?;
        assert_eq!(
            format_model_switch_labels(
                Some(&cc),
                Some("Alpha Pro"),
                &agy,
                "Beta Fast",
                test_harness_name
            ),
            (Some(String::from("Alpha Pro")), String::from("Beta Fast"))
        );
        assert_eq!(
            format_model_switch_labels(None, None, &pi, "Gamma Coder", test_harness_name),
            (None, String::from("Gamma Coder"))
        );
        assert_eq!(
            format_model_switch_labels(
                Some(&pi),
                Some("Shared Model"),
                &cc,
                "Shared Model",
                test_harness_name
            ),
            (
                Some(String::from("Shared Model (Pi)")),
                String::from("Shared Model (Claude Code)"),
            )
        );
        Ok(())
    }

    fn make_attachment_block(
        id: i64,
        attachment: beamshift_contracts::AttachmentBlockDto,
        queued_from: Option<i64>,
    ) -> ManagerBlockDto {
        ManagerBlockDto {
            id,
            created_at: id,
            payload: ManagerBlockPayloadDto::Attachment {
                role: ManagerRole::User,
                attachment,
                queued_from,
            },
        }
    }

    #[test]
    fn groups_user_attachment_and_text_blocks_and_preserves_edit_fork_prev_block_id() {
        use beamshift_contracts::AttachmentBlockDto;

        let img = AttachmentBlockDto {
            storage_name: String::from("shot.png"),
            display_name: String::from("shot.png"),
            media_type: String::from("image/png"),
            size_bytes: 2048,
            is_image: true,
        };
        let pdf = AttachmentBlockDto {
            storage_name: String::from("spec.pdf"),
            display_name: String::from("spec.pdf"),
            media_type: String::from("application/pdf"),
            size_bytes: 4096,
            is_image: false,
        };
        let blocks = vec![
            ManagerBlockDto {
                id: 1,
                created_at: 1,
                payload: ManagerBlockPayloadDto::Text {
                    role: ManagerRole::Assistant,
                    content: String::from("welcome"),
                    queued_from: None,
                },
            },
            make_attachment_block(2, img.clone(), None),
            make_attachment_block(3, pdf.clone(), None),
            ManagerBlockDto {
                id: 4,
                created_at: 4,
                payload: ManagerBlockPayloadDto::Text {
                    role: ManagerRole::User,
                    content: String::from("inspect both"),
                    queued_from: None,
                },
            },
            make_attachment_block(5, img.clone(), Some(99)),
            make_attachment_block(6, pdf.clone(), Some(100)),
        ];

        let turns = build_turns(&blocks, &[]);
        assert_eq!(turns.len(), 4);
        assert_eq!(
            turns[1],
            TurnItem::User {
                key: String::from("u-2"),
                block_id: 4,
                prev_block_id: Some(3),
                branch_prev_block_id: Some(1),
                content: String::from("inspect both"),
                attachments: vec![img.clone(), pdf.clone()],
                has_text: true,
                queued_from: None,
            }
        );
        assert_eq!(
            turns[2],
            TurnItem::User {
                key: String::from("u-5"),
                block_id: 5,
                prev_block_id: Some(4),
                branch_prev_block_id: Some(4),
                content: String::new(),
                attachments: vec![img],
                has_text: false,
                queued_from: Some(99),
            }
        );
        assert_eq!(
            turns[3],
            TurnItem::User {
                key: String::from("u-6"),
                block_id: 6,
                prev_block_id: Some(5),
                branch_prev_block_id: Some(5),
                content: String::new(),
                attachments: vec![pdf],
                has_text: false,
                queued_from: Some(100),
            }
        );
    }

    #[test]
    fn build_turns_threads_draft_metadata_for_succeeded_calls_and_clears_on_error()
    -> Result<(), &'static str> {
        let mut ok_pres = presentation(
            ManagerToolKind::BoardWrite,
            "Attached draft",
            "Draft card mockup",
        );
        ok_pres.task_id = Some(148);
        ok_pres.draft_id = Some(77);
        ok_pres.draft_kind = Some(DraftKindWire::Design);
        ok_pres.draft_path = Some(String::from("/workspace/drafts/mockup.html"));

        let mut err_pres = presentation(
            ManagerToolKind::BoardWrite,
            "Attached draft",
            "Broken draft",
        );
        err_pres.task_id = Some(148);
        err_pres.draft_kind = Some(DraftKindWire::Design);
        err_pres.draft_path = Some(String::from("drafts/missing.html"));

        let blocks = vec![
            ManagerBlockDto {
                id: 1,
                created_at: 1,
                payload: ManagerBlockPayloadDto::ToolCall {
                    call_id: String::from("c-ok"),
                    name: String::from("board_attach_draft"),
                    input: String::from("{}"),
                    interactive: false,
                    presentation: ok_pres,
                },
            },
            ManagerBlockDto {
                id: 2,
                created_at: 2,
                payload: ManagerBlockPayloadDto::ToolResult {
                    call_id: String::from("c-ok"),
                    source_block_id: 1,
                    content: String::from("{}"),
                    render_version: 1,
                    task_id: Some(148),
                    draft_path: Some(String::from("drafts/mockup.html")),
                    status_label: None,
                    description: None,
                    quotes: Vec::new(),
                },
            },
            ManagerBlockDto {
                id: 3,
                created_at: 3,
                payload: ManagerBlockPayloadDto::ToolCall {
                    call_id: String::from("c-err"),
                    name: String::from("board_attach_draft"),
                    input: String::from("{}"),
                    interactive: false,
                    presentation: err_pres,
                },
            },
            ManagerBlockDto {
                id: 4,
                created_at: 4,
                payload: ManagerBlockPayloadDto::ToolError {
                    call_id: String::from("c-err"),
                    source_block_id: 3,
                    message: String::from("Draft file not found."),
                },
            },
        ];

        let turns = build_turns(&blocks, &[]);
        let [TurnItem::Assistant { segments, .. }] = turns.as_slice() else {
            return Err("expected single assistant turn");
        };
        let [AssistantSegment::Spine(nodes)] = segments.as_slice() else {
            return Err("expected single spine segment");
        };
        let [
            SpineNode::Milestone(ok_tool),
            SpineNode::Milestone(err_tool),
        ] = nodes.as_slice()
        else {
            return Err("expected two milestone tool nodes");
        };
        assert_eq!(ok_tool.draft_id, Some(77));
        assert_eq!(ok_tool.draft_kind, Some(DraftKindWire::Design));
        assert_eq!(ok_tool.draft_path.as_deref(), Some("drafts/mockup.html"));
        assert_eq!(err_tool.draft_id, None);
        assert_eq!(err_tool.draft_kind, None);
        assert_eq!(err_tool.draft_path, None);
        Ok(())
    }

    #[test]
    fn build_turns_projects_scheduled_wake_as_distinct_turn_item_not_user_bubble()
    -> Result<(), &'static str> {
        let blocks = vec![
            ManagerBlockDto {
                id: 1,
                created_at: 1,
                payload: ManagerBlockPayloadDto::Text {
                    role: ManagerRole::Assistant,
                    content: String::from("Scheduled check registered."),
                    queued_from: None,
                },
            },
            ManagerBlockDto {
                id: 2,
                created_at: 2,
                payload: ManagerBlockPayloadDto::ScheduledWake {
                    schedule_id: Some(14),
                    label: Some(String::from("CI pulse")),
                    prompt: String::from("Inspect latest workflow run"),
                    fired_at: 1_765_827_758_000,
                },
            },
            ManagerBlockDto {
                id: 3,
                created_at: 3,
                payload: ManagerBlockPayloadDto::Text {
                    role: ManagerRole::Assistant,
                    content: String::from("Latest workflow run is green."),
                    queued_from: None,
                },
            },
        ];

        let turns = build_turns(&blocks, &[]);
        assert_eq!(turns.len(), 3);
        assert!(matches!(turns[0], TurnItem::Assistant { .. }));
        assert!(!matches!(turns[1], TurnItem::User { .. }));
        let TurnItem::ScheduledWake {
            key,
            schedule_id,
            label,
            prompt,
            fired_at,
        } = &turns[1]
        else {
            return Err("expected TurnItem::ScheduledWake");
        };
        assert_eq!(key, "sw-2");
        assert_eq!(*schedule_id, Some(14));
        assert_eq!(label.as_deref(), Some("CI pulse"));
        assert_eq!(prompt, "Inspect latest workflow run");
        assert_eq!(*fired_at, 1_765_827_758_000);
        assert!(matches!(turns[2], TurnItem::Assistant { .. }));
        Ok(())
    }

    #[test]
    fn build_turns_projects_board_notification_as_distinct_turn_item() -> Result<(), &'static str> {
        let markdown = String::from(
            "- [#41] Task #7 moved to Ready (by alice)\n- [#42] Task #8 created (by bob)",
        );
        let blocks = vec![
            ManagerBlockDto {
                id: 1,
                created_at: 1,
                payload: ManagerBlockPayloadDto::Text {
                    role: ManagerRole::Assistant,
                    content: String::from("Monitoring the board."),
                    queued_from: None,
                },
            },
            ManagerBlockDto {
                id: 2,
                created_at: 2,
                payload: ManagerBlockPayloadDto::BoardNotification {
                    from_cursor: 40,
                    to_cursor: 42,
                    event_count: 2,
                    markdown: markdown.clone(),
                    delivered_at: 1_765_827_758_000,
                },
            },
            ManagerBlockDto {
                id: 3,
                created_at: 3,
                payload: ManagerBlockPayloadDto::Text {
                    role: ManagerRole::Assistant,
                    content: String::from("Picked up Task #7."),
                    queued_from: None,
                },
            },
        ];

        let turns = build_turns(&blocks, &[]);
        assert_eq!(turns.len(), 3);
        assert!(matches!(turns[0], TurnItem::Assistant { .. }));
        assert!(!matches!(turns[1], TurnItem::User { .. }));
        let TurnItem::BoardNotification {
            key,
            from_cursor,
            to_cursor,
            event_count,
            markdown: rendered_markdown,
            delivered_at,
        } = &turns[1]
        else {
            return Err("expected TurnItem::BoardNotification");
        };
        assert_eq!(key, "bn-2");
        assert_eq!(*from_cursor, 40);
        assert_eq!(*to_cursor, 42);
        assert_eq!(*event_count, 2);
        assert_eq!(rendered_markdown, &markdown);
        assert_eq!(*delivered_at, 1_765_827_758_000);
        assert!(matches!(turns[2], TurnItem::Assistant { .. }));
        Ok(())
    }

    #[test]
    fn fork_menu_options_and_branch_into_draft_requests_compute_prev_block_ids()
    -> Result<(), &'static str> {
        use beamshift_contracts::{AttachmentBlockDto, ForkManagerContinuationKind};

        use super::{
            FORK_BRANCH_DRAFT_OPTION, FORK_RERUN_OPTION, build_branch_into_draft_kind,
            build_rerun_fork_kind,
        };

        assert_eq!(FORK_RERUN_OPTION.label, "Branch & rerun from here");
        assert!(!FORK_RERUN_OPTION.description.is_empty());
        assert_eq!(FORK_BRANCH_DRAFT_OPTION.label, "Branch into draft");
        assert!(!FORK_BRANCH_DRAFT_OPTION.description.is_empty());

        let blocks = vec![
            ManagerBlockDto {
                id: 10,
                created_at: 10,
                payload: ManagerBlockPayloadDto::Text {
                    role: ManagerRole::User,
                    content: String::from("first prompt"),
                    queued_from: None,
                },
            },
            ManagerBlockDto {
                id: 11,
                created_at: 11,
                payload: ManagerBlockPayloadDto::Text {
                    role: ManagerRole::Assistant,
                    content: String::from("first reply"),
                    queued_from: None,
                },
            },
            ManagerBlockDto {
                id: 12,
                created_at: 12,
                payload: ManagerBlockPayloadDto::Attachment {
                    role: ManagerRole::User,
                    attachment: AttachmentBlockDto {
                        storage_name: String::from("spec.png"),
                        display_name: String::from("spec.png"),
                        media_type: String::from("image/png"),
                        size_bytes: 128,
                        is_image: true,
                    },
                    queued_from: None,
                },
            },
            ManagerBlockDto {
                id: 13,
                created_at: 13,
                payload: ManagerBlockPayloadDto::Text {
                    role: ManagerRole::User,
                    content: String::from("second prompt"),
                    queued_from: None,
                },
            },
        ];

        let turns = build_turns(&blocks, &[]);
        let TurnItem::User {
            block_id: first_id,
            branch_prev_block_id: first_branch_prev,
            ..
        } = &turns[0]
        else {
            return Err("expected first user turn");
        };
        assert_eq!(*first_id, 10);
        assert_eq!(*first_branch_prev, None);
        assert_eq!(
            build_branch_into_draft_kind(*first_branch_prev),
            ForkManagerContinuationKind::NewThread {
                up_to_block_id: None,
                content: None,
            }
        );
        assert_eq!(
            build_rerun_fork_kind(*first_id),
            ForkManagerContinuationKind::Rerun { up_to_block_id: 10 }
        );

        let TurnItem::User {
            block_id: second_id,
            prev_block_id: second_edit_prev,
            branch_prev_block_id: second_branch_prev,
            ..
        } = &turns[2]
        else {
            return Err("expected second user turn");
        };
        assert_eq!(*second_id, 13);
        assert_eq!(*second_edit_prev, Some(12));
        assert_eq!(*second_branch_prev, Some(11));
        assert_eq!(
            build_branch_into_draft_kind(*second_branch_prev),
            ForkManagerContinuationKind::NewThread {
                up_to_block_id: Some(11),
                content: None,
            }
        );
        Ok(())
    }

    #[test]
    fn recovery_actions_appear_only_on_trailing_actionable_block_and_disable_in_flight() {
        use beamshift_contracts::{
            ManagerRecoveryTargetKind, ManagerTurnRecoveryDto, RecoverManagerTurnMode,
        };

        use super::{
            RecoveryActionState, error_recovery_action_state, trailing_fallback_recovery_action,
            unanswered_turn_action_state,
        };

        let trailing_error = Some(ManagerTurnRecoveryDto {
            target_block_id: 25,
            kind: ManagerRecoveryTargetKind::TurnError,
            can_resume: true,
        });
        assert_eq!(
            error_recovery_action_state(12, trailing_error, false, None, false),
            None
        );
        assert_eq!(
            error_recovery_action_state(25, trailing_error, true, None, false),
            None
        );
        assert_eq!(
            error_recovery_action_state(25, trailing_error, false, None, true),
            None
        );
        assert_eq!(
            error_recovery_action_state(25, trailing_error, false, None, false),
            Some(RecoveryActionState {
                target_block_id: 25,
                can_resume: true,
                in_flight_mode: None,
            })
        );
        let in_flight = error_recovery_action_state(
            25,
            trailing_error,
            false,
            Some(RecoverManagerTurnMode::Retry),
            false,
        );
        assert_eq!(
            in_flight,
            Some(RecoveryActionState {
                target_block_id: 25,
                can_resume: true,
                in_flight_mode: Some(RecoverManagerTurnMode::Retry),
            })
        );
        assert!(in_flight.is_some_and(RecoveryActionState::is_disabled));
        assert_eq!(
            unanswered_turn_action_state(25, trailing_error, false, None, false),
            None
        );
        assert_eq!(
            trailing_fallback_recovery_action(&[], trailing_error, false, None, false),
            None
        );

        let unanswered = Some(ManagerTurnRecoveryDto {
            target_block_id: 30,
            kind: ManagerRecoveryTargetKind::UnansweredTurn,
            can_resume: false,
        });
        assert_eq!(
            error_recovery_action_state(30, unanswered, false, None, false),
            None
        );
        let run_action = unanswered_turn_action_state(30, unanswered, false, None, false);
        assert_eq!(
            run_action,
            Some(RecoveryActionState {
                target_block_id: 30,
                can_resume: false,
                in_flight_mode: None,
            })
        );
        assert_eq!(
            run_action.map(RecoveryActionState::preferred_run_turn_mode),
            Some(RecoverManagerTurnMode::Retry)
        );
        assert_eq!(
            unanswered_turn_action_state(29, unanswered, false, None, false),
            None
        );
    }

    #[test]
    fn branch_into_draft_availability_hides_attachment_only_and_flags_mixed_turns() {
        use super::{BranchIntoDraftAvailability, branch_into_draft_availability};

        assert_eq!(
            branch_into_draft_availability(false, true),
            BranchIntoDraftAvailability {
                show_option: false,
                drops_attachments: false,
            }
        );
        assert_eq!(
            branch_into_draft_availability(true, true),
            BranchIntoDraftAvailability {
                show_option: true,
                drops_attachments: true,
            }
        );
        assert_eq!(
            branch_into_draft_availability(true, false),
            BranchIntoDraftAvailability {
                show_option: true,
                drops_attachments: false,
            }
        );
    }

    #[test]
    fn trailing_fallback_recovery_handles_non_user_unanswered_targets_only() {
        use beamshift_contracts::{
            ManagerRecoveryTargetKind, ManagerTurnRecoveryDto, RecoverManagerTurnMode,
        };

        use super::{RecoveryActionState, trailing_fallback_recovery_action};

        let blocks = vec![
            ManagerBlockDto {
                id: 1,
                created_at: 1,
                payload: ManagerBlockPayloadDto::Text {
                    role: ManagerRole::User,
                    content: String::from("check board"),
                    queued_from: None,
                },
            },
            ManagerBlockDto {
                id: 2,
                created_at: 2,
                payload: ManagerBlockPayloadDto::BoardNotification {
                    from_cursor: 1,
                    to_cursor: 2,
                    event_count: 1,
                    markdown: String::from("- [#2] Task created"),
                    delivered_at: 1_765_831_358_000,
                },
            },
        ];
        let turns = build_turns(&blocks, &[]);

        let user_target = Some(ManagerTurnRecoveryDto {
            target_block_id: 1,
            kind: ManagerRecoveryTargetKind::UnansweredTurn,
            can_resume: false,
        });
        assert_eq!(
            trailing_fallback_recovery_action(&turns, user_target, false, None, false),
            None
        );

        let board_target = Some(ManagerTurnRecoveryDto {
            target_block_id: 2,
            kind: ManagerRecoveryTargetKind::UnansweredTurn,
            can_resume: true,
        });
        let fallback = trailing_fallback_recovery_action(&turns, board_target, false, None, false);
        assert_eq!(
            fallback,
            Some(RecoveryActionState {
                target_block_id: 2,
                can_resume: true,
                in_flight_mode: None,
            })
        );
        assert_eq!(
            fallback.map(RecoveryActionState::preferred_run_turn_mode),
            Some(RecoverManagerTurnMode::Resume)
        );
        assert_eq!(
            trailing_fallback_recovery_action(&turns, board_target, true, None, false),
            None
        );
        assert_eq!(
            trailing_fallback_recovery_action(&turns, board_target, false, None, true),
            None
        );

        let hidden_retry_target = Some(ManagerTurnRecoveryDto {
            target_block_id: 99,
            kind: ManagerRecoveryTargetKind::UnansweredTurn,
            can_resume: false,
        });
        assert_eq!(
            trailing_fallback_recovery_action(&turns, hidden_retry_target, false, None, false),
            Some(RecoveryActionState {
                target_block_id: 99,
                can_resume: false,
                in_flight_mode: None,
            })
        );
    }

    #[test]
    fn build_turns_renders_slash_command_command_output_compacted_and_turn_error()
    -> Result<(), &'static str> {
        let blocks = vec![
            ManagerBlockDto {
                id: 10,
                created_at: 100,
                payload: ManagerBlockPayloadDto::SlashCommand {
                    name: String::from("compact"),
                    args: String::from("focus on auth"),
                    harness: String::from("cc"),
                },
            },
            ManagerBlockDto {
                id: 11,
                created_at: 200,
                payload: ManagerBlockPayloadDto::Compacted {
                    reason: ManagerCompactionReason::Manual,
                },
            },
            ManagerBlockDto {
                id: 12,
                created_at: 300,
                payload: ManagerBlockPayloadDto::CommandOutput {
                    content: String::from("Context usage: 18%"),
                    is_error: false,
                },
            },
            ManagerBlockDto {
                id: 13,
                created_at: 400,
                payload: ManagerBlockPayloadDto::SlashCommand {
                    name: String::from("review"),
                    args: String::new(),
                    harness: String::from("codex"),
                },
            },
            ManagerBlockDto {
                id: 14,
                created_at: 500,
                payload: ManagerBlockPayloadDto::CommandOutput {
                    content: String::from("fatal: not a git repository"),
                    is_error: true,
                },
            },
            ManagerBlockDto {
                id: 15,
                created_at: 600,
                payload: ManagerBlockPayloadDto::TurnError {
                    message: String::from("Command failed"),
                },
            },
        ];

        let turns = build_turns(&blocks, &[]);
        assert_eq!(turns.len(), 5);
        assert_eq!(
            turns[0],
            TurnItem::SlashCommand {
                key: String::from("sc-10"),
                name: String::from("compact"),
                args: String::from("focus on auth"),
                harness: String::from("cc"),
            }
        );
        assert_eq!(
            turns[1],
            TurnItem::Compacted {
                key: String::from("cp-11"),
                reason: ManagerCompactionReason::Manual,
            }
        );
        let TurnItem::Assistant {
            key: out_key,
            segments: out_segments,
        } = &turns[2]
        else {
            return Err("expected assistant turn for command output");
        };
        assert_eq!(out_key, "a-12");
        assert_eq!(
            final_copy_target(out_segments),
            Some((0, String::from("Context usage: 18%")))
        );
        assert_eq!(
            out_segments.as_slice(),
            &[AssistantSegment::CommandOutput {
                content: String::from("Context usage: 18%"),
                is_error: false,
            }]
        );
        assert_eq!(
            turns[3],
            TurnItem::SlashCommand {
                key: String::from("sc-13"),
                name: String::from("review"),
                args: String::new(),
                harness: String::from("codex"),
            }
        );
        let TurnItem::Assistant {
            key: err_key,
            segments: err_segments,
        } = &turns[4]
        else {
            return Err("expected assistant turn for error output and turn error");
        };
        assert_eq!(err_key, "a-14");
        assert_eq!(
            final_copy_target(err_segments),
            Some((0, String::from("fatal: not a git repository")))
        );
        let [
            AssistantSegment::CommandOutput {
                content,
                is_error: true,
            },
            AssistantSegment::Spine(nodes),
        ] = err_segments.as_slice()
        else {
            return Err("expected command error output followed by turn error spine");
        };
        assert_eq!(content, "fatal: not a git repository");
        assert_eq!(
            nodes.as_slice(),
            &[SpineNode::TurnError {
                block_id: 15,
                message: String::from("Command failed"),
            }]
        );
        Ok(())
    }

    #[test]
    fn trailing_quiet_nodes_absorb_active_working_while_other_endings_keep_working_row()
    -> Result<(), &'static str> {
        use beamshift_contracts::{ManagerRunStage, ManagerRunStatusDto};

        use super::{
            ActiveWorkingPlacement, assistant_working_placement, resolve_working_status,
            show_standalone_working_row,
        };

        let tool_block =
            |id: i64, call_id: &str, kind: ManagerToolKind, label: &str| ManagerBlockDto {
                id,
                created_at: id,
                payload: ManagerBlockPayloadDto::ToolCall {
                    call_id: call_id.to_owned(),
                    name: String::from("tool"),
                    input: String::new(),
                    interactive: false,
                    presentation: presentation(kind, label, label),
                },
            };
        let result_block = |id: i64, source_block_id: i64, call_id: &str| ManagerBlockDto {
            id,
            created_at: id,
            payload: ManagerBlockPayloadDto::ToolResult {
                call_id: call_id.to_owned(),
                source_block_id,
                content: String::from("ok"),
                render_version: 1,
                task_id: None,
                draft_path: None,
                status_label: None,
                description: None,
                quotes: Vec::new(),
            },
        };
        let thought_block = |id: i64, text: &str| ManagerBlockDto {
            id,
            created_at: id,
            payload: ManagerBlockPayloadDto::Thinking {
                content: text.to_owned(),
            },
        };

        let quiet_cases: [Vec<ManagerBlockDto>; 5] = [
            vec![
                tool_block(1, "c1", ManagerToolKind::FileRead, "spine.rs"),
                result_block(2, 1, "c1"),
            ],
            vec![thought_block(1, "Plan the change")],
            vec![
                tool_block(1, "c1", ManagerToolKind::FileRead, "a.rs"),
                result_block(2, 1, "c1"),
                tool_block(3, "c2", ManagerToolKind::Command, "cargo test"),
                result_block(4, 3, "c2"),
            ],
            vec![thought_block(1, "Step one"), thought_block(2, "Step two")],
            vec![
                thought_block(1, "Inspect"),
                tool_block(2, "c1", ManagerToolKind::FileRead, "a.rs"),
                result_block(3, 2, "c1"),
                tool_block(4, "c2", ManagerToolKind::Edit, "a.rs"),
                result_block(5, 4, "c2"),
            ],
        ];

        for (idx, blocks) in quiet_cases.into_iter().enumerate() {
            let turns = build_turns(&blocks, &[]);
            assert!(!show_standalone_working_row(&turns, true));
            let Some(last) = turns.last() else {
                return Err("expected assistant turn for quiet case");
            };
            let TurnItem::Assistant { segments, .. } = last else {
                return Err("expected assistant turn");
            };
            let Some(AssistantSegment::Spine(nodes)) = segments.last() else {
                return Err("expected trailing spine segment");
            };
            let Some(trailing_node) = nodes.last() else {
                return Err("expected trailing spine node");
            };
            let matched_expected_variant = match idx {
                0 => matches!(trailing_node, SpineNode::Tool(_)),
                1 => matches!(trailing_node, SpineNode::Thinking(_)),
                2 => matches!(trailing_node, SpineNode::ToolChain { .. }),
                3 => matches!(trailing_node, SpineNode::ThinkingChain { .. }),
                4 => matches!(trailing_node, SpineNode::ActivityChain { .. }),
                _ => false,
            };
            assert!(matched_expected_variant);
            assert_eq!(
                assistant_working_placement(last, true, true),
                ActiveWorkingPlacement::TrailingQuietNode
            );
            assert_eq!(
                assistant_working_placement(last, false, true),
                ActiveWorkingPlacement::None
            );
            assert_eq!(
                assistant_working_placement(last, true, false),
                ActiveWorkingPlacement::None
            );
        }

        let working_row_cases: [Vec<ManagerBlockDto>; 5] = [
            vec![
                tool_block(1, "c1", ManagerToolKind::FileRead, "a.rs"),
                result_block(2, 1, "c1"),
                ManagerBlockDto {
                    id: 3,
                    created_at: 3,
                    payload: ManagerBlockPayloadDto::Text {
                        role: ManagerRole::Assistant,
                        content: String::from("Done checking."),
                        queued_from: None,
                    },
                },
            ],
            vec![
                tool_block(1, "c1", ManagerToolKind::BoardWrite, "Updated #252"),
                result_block(2, 1, "c1"),
            ],
            vec![ManagerBlockDto {
                id: 1,
                created_at: 1,
                payload: ManagerBlockPayloadDto::ApprovalRequest {
                    call_block_id: 1,
                    target: String::from("git push"),
                    reason: String::from("Push changes"),
                },
            }],
            vec![ManagerBlockDto {
                id: 1,
                created_at: 1,
                payload: ManagerBlockPayloadDto::Status {
                    kind: ManagerStatusKind::Interrupted,
                    detail: None,
                },
            }],
            vec![ManagerBlockDto {
                id: 1,
                created_at: 1,
                payload: ManagerBlockPayloadDto::TurnError {
                    message: String::from("Timed out"),
                },
            }],
        ];

        for blocks in working_row_cases {
            let turns = build_turns(&blocks, &[]);
            assert!(!show_standalone_working_row(&turns, true));
            let Some(last) = turns.last() else {
                return Err("expected assistant turn for working row case");
            };
            assert_eq!(
                assistant_working_placement(last, true, true),
                ActiveWorkingPlacement::WorkingRow
            );
            assert_eq!(
                assistant_working_placement(last, true, false),
                ActiveWorkingPlacement::None
            );
        }

        let streaming_prose_turns = build_turns(
            &[
                tool_block(1, "c1", ManagerToolKind::FileRead, "a.rs"),
                result_block(2, 1, "c1"),
            ],
            &[ManagerStreamingTailDto {
                stream_id: String::from("s1"),
                kind: ManagerStreamKind::Text,
                content: String::from("Writing reply"),
                updated_at: 3,
            }],
        );
        let Some(streaming_prose) = streaming_prose_turns.last() else {
            return Err("expected streaming prose turn");
        };
        assert_eq!(
            assistant_working_placement(streaming_prose, true, true),
            ActiveWorkingPlacement::None
        );

        let running_milestone_turns = build_turns(
            &[tool_block(
                1,
                "c1",
                ManagerToolKind::BoardWrite,
                "Updating #252",
            )],
            &[],
        );
        let Some(running_milestone) = running_milestone_turns.last() else {
            return Err("expected running milestone turn");
        };
        assert_eq!(
            assistant_working_placement(running_milestone, true, true),
            ActiveWorkingPlacement::None
        );

        let running_milestone_then_done_tool_turns = build_turns(
            &[
                tool_block(1, "c1", ManagerToolKind::BoardWrite, "Updating #252"),
                tool_block(2, "c2", ManagerToolKind::FileRead, "spine.rs"),
                result_block(3, 2, "c2"),
            ],
            &[],
        );
        let Some(running_milestone_then_done_tool) = running_milestone_then_done_tool_turns.last()
        else {
            return Err("expected running milestone followed by done tool turn");
        };
        assert_eq!(
            assistant_working_placement(running_milestone_then_done_tool, true, true),
            ActiveWorkingPlacement::None
        );

        let running_chain_approval_done_tool_turns = build_turns(
            &[
                tool_block(1, "c1", ManagerToolKind::Command, "cargo test"),
                ManagerBlockDto {
                    id: 2,
                    created_at: 2,
                    payload: ManagerBlockPayloadDto::ApprovalRequest {
                        call_block_id: 1,
                        target: String::from("cargo test"),
                        reason: String::from("Run tests"),
                    },
                },
                tool_block(3, "c2", ManagerToolKind::FileRead, "spine.rs"),
                result_block(4, 3, "c2"),
            ],
            &[],
        );
        let Some(running_chain_approval_done_tool) = running_chain_approval_done_tool_turns.last()
        else {
            return Err("expected running chain, approval, and done tool turn");
        };
        assert_eq!(
            assistant_working_placement(running_chain_approval_done_tool, true, true),
            ActiveWorkingPlacement::None
        );

        let running_only_quiet_turns = build_turns(
            &[tool_block(1, "c1", ManagerToolKind::Command, "cargo test")],
            &[],
        );
        let Some(running_only_quiet) = running_only_quiet_turns.last() else {
            return Err("expected running quiet tool turn");
        };
        assert_eq!(
            assistant_working_placement(running_only_quiet, true, true),
            ActiveWorkingPlacement::TrailingQuietNode
        );

        assert!(show_standalone_working_row(&[], true));
        assert!(!show_standalone_working_row(&[], false));
        let user_only_turns = build_turns(
            &[ManagerBlockDto {
                id: 1,
                created_at: 1,
                payload: ManagerBlockPayloadDto::Text {
                    role: ManagerRole::User,
                    content: String::from("Hello"),
                    queued_from: None,
                },
            }],
            &[],
        );
        assert!(show_standalone_working_row(&user_only_turns, true));
        assert!(!show_standalone_working_row(&user_only_turns, false));

        let compacting = ManagerRunStatusDto {
            stage: ManagerRunStage::CompactingHistory,
            harness: None,
            nix: None,
            progress_bps: None,
        };
        assert_eq!(
            resolve_working_status(Some(&compacting), |id| id.as_str().to_owned()).label,
            "Compacting conversation\u{2026}"
        );
        assert_eq!(
            resolve_working_status(None, |id| id.as_str().to_owned()).label,
            "Working\u{2026}"
        );
        Ok(())
    }

    #[test]
    fn idle_turn_with_active_background_work_suppresses_working_row_and_inline_status()
    -> Result<(), &'static str> {
        use super::{
            ActiveWorkingPlacement, assistant_working_placement, show_standalone_working_row,
        };

        let prose_blocks = vec![ManagerBlockDto {
            id: 1,
            created_at: 1,
            payload: ManagerBlockPayloadDto::Text {
                role: ManagerRole::Assistant,
                content: String::from("Running subagents in the background."),
                queued_from: None,
            },
        }];
        let idle_prose_turns = build_turns_with_running(&prose_blocks, &[], false);
        let Some(idle_prose_tail) = idle_prose_turns.last() else {
            return Err("expected assistant prose turn");
        };
        assert!(!show_standalone_working_row(&idle_prose_turns, false));
        assert_eq!(
            assistant_working_placement(idle_prose_tail, true, false),
            ActiveWorkingPlacement::None
        );

        let active_prose_turns = build_turns_with_running(&prose_blocks, &[], true);
        let Some(active_prose_tail) = active_prose_turns.last() else {
            return Err("expected running assistant prose turn");
        };
        assert_eq!(
            assistant_working_placement(active_prose_tail, true, true),
            ActiveWorkingPlacement::WorkingRow
        );

        let quiet_blocks = vec![
            ManagerBlockDto {
                id: 10,
                created_at: 10,
                payload: ManagerBlockPayloadDto::ToolCall {
                    call_id: String::from("c1"),
                    name: String::from("read_file"),
                    input: String::new(),
                    interactive: false,
                    presentation: presentation(ManagerToolKind::FileRead, "strip.rs", "strip.rs"),
                },
            },
            ManagerBlockDto {
                id: 11,
                created_at: 11,
                payload: ManagerBlockPayloadDto::ToolResult {
                    call_id: String::from("c1"),
                    source_block_id: 10,
                    content: String::from("ok"),
                    render_version: 1,
                    task_id: None,
                    draft_path: None,
                    status_label: None,
                    description: None,
                    quotes: Vec::new(),
                },
            },
        ];
        let idle_quiet_turns = build_turns_with_running(&quiet_blocks, &[], false);
        let Some(idle_quiet_tail) = idle_quiet_turns.last() else {
            return Err("expected trailing quiet turn");
        };
        assert_eq!(
            assistant_working_placement(idle_quiet_tail, true, false),
            ActiveWorkingPlacement::None
        );

        let active_quiet_turns = build_turns_with_running(&quiet_blocks, &[], true);
        let Some(active_quiet_tail) = active_quiet_turns.last() else {
            return Err("expected running trailing quiet turn");
        };
        assert_eq!(
            assistant_working_placement(active_quiet_tail, true, true),
            ActiveWorkingPlacement::TrailingQuietNode
        );

        let user_blocks = vec![ManagerBlockDto {
            id: 20,
            created_at: 20,
            payload: ManagerBlockPayloadDto::Text {
                role: ManagerRole::User,
                content: String::from("Check status"),
                queued_from: None,
            },
        }];
        let user_turns = build_turns_with_running(&user_blocks, &[], false);
        assert!(!show_standalone_working_row(&user_turns, false));
        assert!(show_standalone_working_row(&user_turns, true));
        Ok(())
    }

    #[test]
    fn empty_command_output_skips_silent_completion_without_key_leak_and_shows_fallback_for_error()
    -> Result<(), &'static str> {
        let blocks = vec![
            ManagerBlockDto {
                id: 20,
                created_at: 100,
                payload: ManagerBlockPayloadDto::SlashCommand {
                    name: String::from("clear"),
                    args: String::new(),
                    harness: String::from("cc"),
                },
            },
            ManagerBlockDto {
                id: 21,
                created_at: 200,
                payload: ManagerBlockPayloadDto::CommandOutput {
                    content: String::from("   \n\t  "),
                    is_error: false,
                },
            },
            ManagerBlockDto {
                id: 22,
                created_at: 300,
                payload: ManagerBlockPayloadDto::Text {
                    role: ManagerRole::Assistant,
                    content: String::from("Ready."),
                    queued_from: None,
                },
            },
            ManagerBlockDto {
                id: 23,
                created_at: 400,
                payload: ManagerBlockPayloadDto::SlashCommand {
                    name: String::from("status"),
                    args: String::new(),
                    harness: String::from("codex"),
                },
            },
            ManagerBlockDto {
                id: 24,
                created_at: 500,
                payload: ManagerBlockPayloadDto::CommandOutput {
                    content: String::from("   "),
                    is_error: true,
                },
            },
        ];

        let turns = build_turns(&blocks, &[]);
        assert_eq!(turns.len(), 4);
        let TurnItem::Assistant {
            key: next_key,
            segments: next_segments,
            ..
        } = &turns[1]
        else {
            return Err("expected assistant turn after silent command output");
        };
        assert_eq!(next_key, "a-22");
        assert_eq!(
            next_segments.as_slice(),
            &[AssistantSegment::Prose {
                content: String::from("Ready."),
                streaming: false,
            }]
        );

        let TurnItem::Assistant {
            key: err_key,
            segments: err_segments,
        } = &turns[3]
        else {
            return Err("expected assistant turn for empty error command output");
        };
        assert_eq!(err_key, "a-24");
        assert_eq!(
            final_copy_target(err_segments),
            Some((0, String::from("Command failed.")))
        );
        assert_eq!(
            err_segments.as_slice(),
            &[AssistantSegment::CommandOutput {
                content: String::from("Command failed."),
                is_error: true,
            }]
        );
        Ok(())
    }

    #[test]
    fn finished_turn_and_superseded_read_chains_settle_without_shimmer() -> Result<(), &'static str>
    {
        let blocks = vec![
            ManagerBlockDto {
                id: 1,
                created_at: 1,
                payload: ManagerBlockPayloadDto::ToolCall {
                    call_id: String::from("c-unclosed-read"),
                    name: String::from("read_file"),
                    input: String::from(r#"{"Path":"assets/logo.png"}"#),
                    interactive: false,
                    presentation: presentation(ManagerToolKind::FileRead, "logo.png", "logo.png"),
                },
            },
            ManagerBlockDto {
                id: 2,
                created_at: 2,
                payload: ManagerBlockPayloadDto::ToolCall {
                    call_id: String::from("c-done-read"),
                    name: String::from("read_file"),
                    input: String::from(r#"{"Path":"src/lib.rs"}"#),
                    interactive: false,
                    presentation: presentation(ManagerToolKind::FileRead, "lib.rs", "lib.rs"),
                },
            },
            ManagerBlockDto {
                id: 3,
                created_at: 3,
                payload: ManagerBlockPayloadDto::ToolResult {
                    call_id: String::from("c-done-read"),
                    source_block_id: 2,
                    content: String::from("pub mod manager;"),
                    render_version: 1,
                    task_id: None,
                    draft_path: None,
                    status_label: None,
                    description: None,
                    quotes: Vec::new(),
                },
            },
            ManagerBlockDto {
                id: 4,
                created_at: 4,
                payload: ManagerBlockPayloadDto::Text {
                    role: ManagerRole::Assistant,
                    content: String::from("Checked both files."),
                    queued_from: None,
                },
            },
            ManagerBlockDto {
                id: 5,
                created_at: 5,
                payload: ManagerBlockPayloadDto::ToolCall {
                    call_id: String::from("c-trailing-cmd"),
                    name: String::from("run_command"),
                    input: String::from(r#"{"CommandLine":"cargo test"}"#),
                    interactive: false,
                    presentation: presentation(
                        ManagerToolKind::Command,
                        "cargo test",
                        "cargo test",
                    ),
                },
            },
        ];

        let running_turns = build_turns_with_running(&blocks, &[], true);
        let [TurnItem::Assistant { segments, .. }] = running_turns.as_slice() else {
            return Err("expected single assistant turn while running");
        };
        assert_eq!(segments.len(), 3);
        assert!(
            !segment_has_active_indicator(&segments[0]),
            "superseded earlier explore chain must not stay live"
        );
        assert!(
            segment_has_active_indicator(&segments[2]),
            "latest trailing command must stay live while turn is running"
        );
        assert_eq!(
            final_copy_target(segments),
            Some((1, String::from("Checked both files.")))
        );

        let finished_turns = build_turns_with_running(&blocks, &[], false);
        let [
            TurnItem::Assistant {
                segments: finished_segments,
                ..
            },
        ] = finished_turns.as_slice()
        else {
            return Err("expected single assistant turn when finished");
        };
        assert!(
            finished_segments
                .iter()
                .all(|seg| !segment_has_active_indicator(seg)),
            "finished turn must not render any live/shimmering tool or chain"
        );
        let AssistantSegment::Spine(trailing_nodes) = &finished_segments[2] else {
            return Err("expected trailing spine segment");
        };
        assert!(matches!(
            trailing_nodes.as_slice(),
            [SpineNode::Milestone(tool)] if tool.status == ToolRunStatus::Error
        ));
        Ok(())
    }

    #[test]
    fn parallel_running_tools_stay_live_across_sibling_results_and_model_switches()
    -> Result<(), &'static str> {
        let blocks = vec![
            ManagerBlockDto {
                id: 1,
                created_at: 1,
                payload: ManagerBlockPayloadDto::ToolCall {
                    call_id: String::from("c-parallel-a"),
                    name: String::from("read_file"),
                    input: String::from(r#"{"Path":"src/a.rs"}"#),
                    interactive: false,
                    presentation: presentation(ManagerToolKind::FileRead, "a.rs", "a.rs"),
                },
            },
            ManagerBlockDto {
                id: 2,
                created_at: 2,
                payload: ManagerBlockPayloadDto::ToolCall {
                    call_id: String::from("c-parallel-b"),
                    name: String::from("read_file"),
                    input: String::from(r#"{"Path":"src/b.rs"}"#),
                    interactive: false,
                    presentation: presentation(ManagerToolKind::FileRead, "b.rs", "b.rs"),
                },
            },
            ManagerBlockDto {
                id: 3,
                created_at: 3,
                payload: ManagerBlockPayloadDto::ToolResult {
                    call_id: String::from("c-parallel-b"),
                    source_block_id: 2,
                    content: String::from("fn b() {}"),
                    render_version: 1,
                    task_id: None,
                    draft_path: None,
                    status_label: None,
                    description: None,
                    quotes: Vec::new(),
                },
            },
            ManagerBlockDto {
                id: 4,
                created_at: 4,
                payload: ManagerBlockPayloadDto::ModelSwitch {
                    from_harness: None,
                    from_model: None,
                    to_harness: HarnessId::parse("agy").map_err(|_| "invalid harness id")?,
                    to_model: String::from("m2"),
                    compacted: false,
                },
            },
        ];

        let turns = build_turns_with_running(&blocks, &[], true);
        let Some(TurnItem::Assistant { segments, .. }) = turns.first() else {
            return Err("expected leading assistant turn");
        };
        assert!(
            segments.iter().any(segment_has_active_indicator),
            "parallel unfinished tool must remain running when sibling finishes or model switches"
        );
        Ok(())
    }

    #[test]
    fn final_copy_target_copies_only_the_last_response_not_earlier_progress_updates() {
        let segments = vec![
            AssistantSegment::Prose {
                content: String::from("Inspecting config..."),
                streaming: false,
            },
            AssistantSegment::Spine(Vec::new()),
            AssistantSegment::Prose {
                content: String::from("Running tests..."),
                streaming: false,
            },
            AssistantSegment::Spine(Vec::new()),
            AssistantSegment::Prose {
                content: String::from("Final summary part 1."),
                streaming: false,
            },
            AssistantSegment::Prose {
                content: String::from("Final summary part 2."),
                streaming: false,
            },
            AssistantSegment::Spine(Vec::new()),
        ];

        assert_eq!(
            final_copy_target(&segments),
            Some((
                5,
                String::from("Final summary part 1.\n\nFinal summary part 2.")
            ))
        );
        assert_eq!(
            final_copy_target(&[
                AssistantSegment::Spine(Vec::new()),
                AssistantSegment::Prose {
                    content: String::from("   "),
                    streaming: false,
                },
            ]),
            None
        );
    }

    #[test]
    fn skill_injection_blocks_stay_chronological_without_splitting_turns_and_hide_system_prompt()
    -> Result<(), &'static str> {
        use beamshift_contracts::{
            ManagerInjectedContextItemDto, ManagerInjectedItemKind, ManagerSkillInjectionPhase,
        };

        let skill_item = ManagerInjectedContextItemDto {
            id: String::from("writing-rust"),
            title: String::from("Writing Rust"),
            kind: ManagerInjectedItemKind::Skill,
            content: String::from("Prefer iterators."),
        };
        let guidance_item = ManagerInjectedContextItemDto {
            id: String::from("gemini-neon"),
            title: String::from("gemini-neon"),
            kind: ManagerInjectedItemKind::ModelGuidance,
            content: String::from("Keep edits focused."),
        };

        let blocks = vec![
            ManagerBlockDto {
                id: 1,
                created_at: 1,
                payload: ManagerBlockPayloadDto::SystemPrompt {
                    content: String::from("Base manager instructions"),
                },
            },
            ManagerBlockDto {
                id: 2,
                created_at: 2,
                payload: ManagerBlockPayloadDto::SkillInjection {
                    phase: ManagerSkillInjectionPhase::SessionStart,
                    items: vec![skill_item.clone()],
                },
            },
            ManagerBlockDto {
                id: 3,
                created_at: 3,
                payload: ManagerBlockPayloadDto::Text {
                    role: ManagerRole::User,
                    content: String::from("Implement feature"),
                    queued_from: None,
                },
            },
            ManagerBlockDto {
                id: 4,
                created_at: 4,
                payload: ManagerBlockPayloadDto::SkillInjection {
                    phase: ManagerSkillInjectionPhase::TurnAddendum,
                    items: vec![guidance_item.clone()],
                },
            },
            ManagerBlockDto {
                id: 5,
                created_at: 5,
                payload: ManagerBlockPayloadDto::Thinking {
                    content: String::from("Planning changes"),
                },
            },
            ManagerBlockDto {
                id: 6,
                created_at: 6,
                payload: ManagerBlockPayloadDto::Text {
                    role: ManagerRole::Assistant,
                    content: String::from("Done."),
                    queued_from: None,
                },
            },
        ];

        let turns = build_turns_with_running(&blocks, &[], false);
        let [
            TurnItem::Assistant {
                segments: session_segments,
                ..
            },
            TurnItem::User {
                block_id: 3,
                content: user_content,
                ..
            },
            TurnItem::Assistant {
                segments: reply_segments,
                ..
            },
        ] = turns.as_slice()
        else {
            return Err("expected session injection, user turn, and single assistant reply turn");
        };
        assert_eq!(user_content, "Implement feature");
        let [AssistantSegment::Spine(session_nodes)] = session_segments.as_slice() else {
            return Err("expected session-start spine segment");
        };
        assert!(matches!(
            session_nodes.as_slice(),
            [SpineNode::SkillInjection {
                block_id: 2,
                phase: ManagerSkillInjectionPhase::SessionStart,
                items,
            }] if items == &[skill_item]
        ));

        let [
            AssistantSegment::Spine(reply_nodes),
            AssistantSegment::Prose {
                content: reply_text,
                streaming: false,
            },
        ] = reply_segments.as_slice()
        else {
            return Err("expected single spine followed by prose in assistant turn");
        };
        assert_eq!(reply_text, "Done.");
        assert!(matches!(
            reply_nodes.as_slice(),
            [
                SpineNode::SkillInjection {
                    block_id: 4,
                    phase: ManagerSkillInjectionPhase::TurnAddendum,
                    items,
                },
                SpineNode::Thinking(step),
            ] if items == &[guidance_item] && step.content == "Planning changes"
        ));

        let subagent_blocks = vec![
            ManagerBlockDto {
                id: 10,
                created_at: 10,
                payload: ManagerBlockPayloadDto::SystemPrompt {
                    content: String::from("Subagent base prompt"),
                },
            },
            ManagerBlockDto {
                id: 11,
                created_at: 11,
                payload: ManagerBlockPayloadDto::SkillInjection {
                    phase: ManagerSkillInjectionPhase::SubagentStart,
                    items: vec![ManagerInjectedContextItemDto {
                        id: String::from("review-protocol"),
                        title: String::from("Review Protocol"),
                        kind: ManagerInjectedItemKind::ReviewProtocol,
                        content: String::from("Verify on real code."),
                    }],
                },
            },
            ManagerBlockDto {
                id: 12,
                created_at: 12,
                payload: ManagerBlockPayloadDto::ToolCall {
                    call_id: String::from("c-sub"),
                    name: String::from("read_file"),
                    input: String::from(r#"{"Path":"src/lib.rs"}"#),
                    interactive: false,
                    presentation: presentation(ManagerToolKind::FileRead, "lib.rs", "lib.rs"),
                },
            },
            ManagerBlockDto {
                id: 13,
                created_at: 13,
                payload: ManagerBlockPayloadDto::ToolResult {
                    call_id: String::from("c-sub"),
                    source_block_id: 12,
                    content: String::from("fn main() {}"),
                    render_version: 1,
                    task_id: None,
                    draft_path: None,
                    status_label: None,
                    description: None,
                    quotes: Vec::new(),
                },
            },
            ManagerBlockDto {
                id: 14,
                created_at: 14,
                payload: ManagerBlockPayloadDto::Text {
                    role: ManagerRole::Assistant,
                    content: String::from("Reviewed."),
                    queued_from: None,
                },
            },
        ];
        let subagent_turns = build_turns_with_running(&subagent_blocks, &[], false);
        let [TurnItem::Assistant { segments, .. }] = subagent_turns.as_slice() else {
            return Err("expected single assistant turn for subagent transcript");
        };
        let [
            AssistantSegment::Spine(sub_nodes),
            AssistantSegment::Prose { content, .. },
        ] = segments.as_slice()
        else {
            return Err("expected spine then prose in subagent transcript");
        };
        assert_eq!(content, "Reviewed.");
        assert!(matches!(
            sub_nodes.as_slice(),
            [
                SpineNode::SkillInjection {
                    block_id: 11,
                    phase: ManagerSkillInjectionPhase::SubagentStart,
                    ..
                },
                SpineNode::Tool(_),
            ]
        ));
        Ok(())
    }

    #[test]
    fn system_notice_blocks_stay_chronological_and_break_quiet_chains() -> Result<(), &'static str>
    {
        use beamshift_contracts::ManagerSystemNoticeCategory;

        let blocks = vec![
            ManagerBlockDto {
                id: 1,
                created_at: 1,
                payload: ManagerBlockPayloadDto::Text {
                    role: ManagerRole::User,
                    content: String::from("Run cargo test"),
                    queued_from: None,
                },
            },
            ManagerBlockDto {
                id: 2,
                created_at: 2,
                payload: ManagerBlockPayloadDto::Thinking {
                    content: String::from("Starting test run"),
                },
            },
            ManagerBlockDto {
                id: 3,
                created_at: 3,
                payload: ManagerBlockPayloadDto::SystemNotice {
                    category: ManagerSystemNoticeCategory::VmMemory,
                    source: String::from("PreInvocation hook"),
                    content: String::from("Host memory is 91% used."),
                },
            },
            ManagerBlockDto {
                id: 4,
                created_at: 4,
                payload: ManagerBlockPayloadDto::Thinking {
                    content: String::from("Limiting parallel jobs"),
                },
            },
            ManagerBlockDto {
                id: 5,
                created_at: 5,
                payload: ManagerBlockPayloadDto::Text {
                    role: ManagerRole::Assistant,
                    content: String::from("Tests passed."),
                    queued_from: None,
                },
            },
        ];

        let turns = build_turns_with_running(&blocks, &[], false);
        let [
            TurnItem::User { block_id: 1, .. },
            TurnItem::Assistant { segments, .. },
        ] = turns.as_slice()
        else {
            return Err("expected user turn and single assistant reply containing system notice");
        };
        let [
            AssistantSegment::Spine(nodes),
            AssistantSegment::Prose { content, .. },
        ] = segments.as_slice()
        else {
            return Err("expected spine followed by assistant prose");
        };
        assert_eq!(content, "Tests passed.");
        assert!(matches!(
            nodes.as_slice(),
            [
                SpineNode::Thinking(_),
                SpineNode::SystemNotice {
                    block_id: 3,
                    category: ManagerSystemNoticeCategory::VmMemory,
                    source,
                    content: notice_content,
                },
                SpineNode::Thinking(_),
            ] if source == "PreInvocation hook" && notice_content == "Host memory is 91% used."
        ));
        Ok(())
    }
}
