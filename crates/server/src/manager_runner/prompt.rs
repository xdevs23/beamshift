// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::path::{Component, Path, PathBuf};

use beamshift_agent_protocol::TurnAttachment;
use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
use beamshift_core::attachment::StoredAttachment;
use beamshift_core::ledger::{Block, BlockId, BlockPayload, Role, StatusKind};
use beamshift_core::manager_catalog::CatalogModel;
use beamshift_core::project::{Project, ProjectSourceKind};
use beamshift_core::schedule::{DEFAULT_VM_TIMEZONE, MIN_RECURRING_INTERVAL_SECS, ScheduleId};
use beamshift_core::subagent::{SubagentId, SubagentStatus};
use beamshift_core::worktree::ProjectWorktree;
use beamshift_ledger::agency::Agency;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tracing::{debug, warn};

use crate::harness_policy::HarnessPolicy;
use crate::manager_attachments::WORKSPACE_ATTACHMENTS_DIR;
use crate::manager_catalog::{ConversationConfig, effort_to_wire, resolve_config};
use crate::manager_records::{active_conversation_config, latest_conversation_config_for_harness};
use crate::manager_vm::{MANAGER_PROJECT_MOUNT_PATH, ProjectMountDir};

use super::TurnContext;
use super::error::ManagerRunnerError;

pub(super) struct ResolvedTurnConfig {
    pub(super) harness: HarnessId,
    pub(super) model: String,
    pub(super) effort: ReasoningEffortLevel,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum SessionSeed {
    ContinueNative,
    PriorTranscript,
    HandoffSummary(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrailingTriggerFocus {
    UserMessage,
    ScheduledWake,
    BoardNotification,
    SubagentNotification,
    ScheduledWakeAndBoardNotification,
    ScheduledWakeAndSubagentNotification,
    BoardAndSubagentNotification,
    AllAutonomousTriggers,
}

impl TrailingTriggerFocus {
    const fn directive(self) -> &'static str {
        match self {
            Self::UserMessage => "respond to the latest user message",
            Self::ScheduledWake => "handle the latest scheduled wake",
            Self::BoardNotification => "handle the latest board update",
            Self::SubagentNotification => "handle the latest subagent update",
            Self::ScheduledWakeAndBoardNotification => {
                "handle the latest scheduled wake and board update"
            }
            Self::ScheduledWakeAndSubagentNotification => {
                "handle the latest scheduled wake and subagent update"
            }
            Self::BoardAndSubagentNotification => {
                "handle the latest board update and subagent update"
            }
            Self::AllAutonomousTriggers => {
                "handle the latest scheduled wake, board update, and subagent update"
            }
        }
    }
}

pub(super) struct TrailingUserPrompt {
    split_idx: usize,
    latest_prompt: String,
    attachments: Vec<StoredAttachment>,
    focus: TrailingTriggerFocus,
}

fn ensure_turn_harness_usable(
    harnesses: &HarnessPolicy,
    allowed_harnesses: &[HarnessId],
    harness: &HarnessId,
) -> Result<(), ManagerRunnerError> {
    if !harnesses.is_registered(harness) {
        return Err(ManagerRunnerError::UnknownHarness {
            harness: harness.clone(),
        });
    }
    if !allowed_harnesses.contains(harness) {
        return Err(ManagerRunnerError::HarnessConsentRequired {
            harness: harness.clone(),
            display_name: harnesses.display_name(harness).to_owned(),
        });
    }
    Ok(())
}

pub(super) fn resolve_turn_config(
    harnesses: &HarnessPolicy,
    ctx: &TurnContext,
) -> Result<ResolvedTurnConfig, ManagerRunnerError> {
    if let Some(cfg) = active_conversation_config(&ctx.blocks) {
        ensure_turn_harness_usable(harnesses, &ctx.allowed_harnesses, &cfg.harness)?;
        return Ok(ResolvedTurnConfig {
            harness: cfg.harness,
            model: cfg.model,
            effort: effort_to_wire(cfg.reasoning_effort),
        });
    }
    let pinned_harness = match ctx
        .existing_session
        .as_ref()
        .filter(|session| session.harness_session_id.is_some())
    {
        Some(session) => {
            ensure_turn_harness_usable(harnesses, &ctx.allowed_harnesses, &session.harness)?;
            Some(&session.harness)
        }
        None => None,
    };
    let config = resolve_config(harnesses, &ctx.models, None, pinned_harness, None, None)
        .map_err(|source| ManagerRunnerError::ConfigSelection { source })?;
    ensure_turn_harness_usable(harnesses, &ctx.allowed_harnesses, &config.harness)?;
    Ok(ResolvedTurnConfig {
        harness: config.harness,
        model: config.model,
        effort: effort_to_wire(config.reasoning_effort),
    })
}

pub(super) fn resolve_prior_harness_config(
    harnesses: &HarnessPolicy,
    ctx: &TurnContext,
    harness: &HarnessId,
) -> Option<ResolvedTurnConfig> {
    let config = if let Some(cfg) = latest_conversation_config_for_harness(&ctx.blocks, harness) {
        match resolve_config(
            harnesses,
            &ctx.models,
            Some(&cfg),
            Some(harness),
            Some(&cfg.model),
            Some(effort_to_wire(cfg.reasoning_effort)),
        ) {
            Ok(resolved) => resolved,
            Err(err) => {
                debug!(
                    %harness,
                    model = %cfg.model,
                    error = &err as &dyn Error,
                    "prior harness model and effort rejected; retrying with default effort"
                );
                match resolve_config(
                    harnesses,
                    &ctx.models,
                    None,
                    Some(harness),
                    Some(&cfg.model),
                    None,
                ) {
                    Ok(resolved) => resolved,
                    Err(model_err) => {
                        warn!(
                            %harness,
                            model = %cfg.model,
                            error = &model_err as &dyn Error,
                            "prior harness model unavailable in catalog; falling back to default harness model"
                        );
                        resolve_default_harness_config(harnesses, &ctx.models, harness)?
                    }
                }
            }
        }
    } else {
        resolve_default_harness_config(harnesses, &ctx.models, harness)?
    };
    Some(ResolvedTurnConfig {
        harness: config.harness,
        model: config.model,
        effort: effort_to_wire(config.reasoning_effort),
    })
}

fn resolve_default_harness_config(
    harnesses: &HarnessPolicy,
    models: &[CatalogModel],
    harness: &HarnessId,
) -> Option<ConversationConfig> {
    match resolve_config(harnesses, models, None, Some(harness), None, None) {
        Ok(resolved) => Some(resolved),
        Err(err) => {
            warn!(
                %harness,
                error = &err as &dyn Error,
                "failed to resolve default catalog model for prior harness"
            );
            None
        }
    }
}

pub(super) fn resolve_project_git_dir(project: &Project) -> Option<PathBuf> {
    if let Some(managed) = project.managed_git_dir()
        && managed.is_dir()
    {
        return Some(managed.to_path_buf());
    }
    let dot_git = Path::new(&project.root_path).join(".git");
    dot_git.is_dir().then_some(dot_git)
}

pub(super) fn resolve_project_dir(
    project: &Project,
    primary_worktree: Option<&ProjectWorktree>,
) -> Option<ProjectMountDir> {
    match project.source_kind {
        ProjectSourceKind::Local => {
            if project.root_path.trim().is_empty() {
                return None;
            }
            Some(ProjectMountDir::Local(PathBuf::from(&project.root_path)))
        }
        ProjectSourceKind::ManagedGit => {
            let worktree = primary_worktree?;
            if !worktree.is_primary
                || worktree.project_id != project.id
                || worktree.path.trim().is_empty()
            {
                return None;
            }
            let path = PathBuf::from(&worktree.path);
            path.is_dir().then(|| ProjectMountDir::ManagedWorktree {
                worktree_id: worktree.id.clone(),
                path,
            })
        }
    }
}

pub(super) fn manager_system_prompt(has_git_repo: bool, has_project_dir: bool) -> String {
    let mut prompt = format!(
        "You are the Project Manager for this project. Use the Beamshift project board MCP tools to inspect and manage milestones, tasks, comments, requests, and drafts. Classify tasks and subtasks with `task_type` (`bug`, `feature`, `todo`, `chore`, `research`; defaults to `todo`) when creating or refining work. You may mark subtasks done after review, but neither you nor other agents can move tasks out of `recorded` (e.g., `recorded` -> `ready`) or back into `recorded`: only the user promotes `recorded` tasks to `ready`, shelves tasks into `recorded`, or confirms top-level tasks `done`. Your working directory is scoped exclusively to this single conversation and is not visible to other Project Manager chats or coding agents; persist any design or technical draft, spec, or note meant to be shared across chats, with coding agents, or with the user on the board via task descriptions, comments, or `board_attach_draft`, never by referencing a local workspace file path alone. Use `board_list_drafts` and `board_get_draft` to discover and read existing board drafts. When creating or refining tasks from user feedback, attach exact verbatim user quotes with `board_add_snippet` (and remove outdated or mistaken quotes with `board_delete_snippet`). When board notifications are enabled for this conversation, project board updates (comments, task changes, requests, and drafts) arrive automatically; you can also call board_get_changes with after_cursor to poll incremental changes. You can also schedule future wakes for this conversation with schedule_create, schedule_list, schedule_update, and schedule_cancel (cron expressions default to {DEFAULT_VM_TIMEZONE} matching the VM, recurring intervals require at least {MIN_RECURRING_INTERVAL_SECS} seconds, and due schedules wake this conversation automatically). To delegate parallel research, analysis, or drafting work, use the Beamshift subagent MCP tools (`subagent_list_models`, `subagent_spawn`, `subagent_send_message`, `subagent_stop`, `subagent_list`, and `subagent_get_result`) rather than built-in CLI subagents; after spawning subagents, end your turn instead of polling and Beamshift will wake this conversation automatically when subagent results arrive. Do not run host commands.",
    );
    match (has_git_repo, has_project_dir) {
        (true, true) => {
            prompt.push_str(
                " A read-only checkout of the project's primary default-branch worktree is mounted at ",
            );
            prompt.push_str(MANAGER_PROJECT_MOUNT_PATH);
            prompt.push_str(
                "; browse and read source files directly there. A read-only Git repository is mounted at /repo.git; run read-only git commands against /repo.git rather than ",
            );
            prompt.push_str(MANAGER_PROJECT_MOUNT_PATH);
            prompt.push_str(" because ");
            prompt.push_str(MANAGER_PROJECT_MOUNT_PATH);
            prompt.push_str("/.git references a host path that is unavailable inside the VM.");
        }
        (false, true) => {
            prompt.push_str(" A read-only view of the project's local working tree is mounted at ");
            prompt.push_str(MANAGER_PROJECT_MOUNT_PATH);
            prompt.push_str("; inspect source files there read-only.");
        }
        (true, false) => {
            prompt.push_str(
                " A read-only Git mirror of the project repository is mounted at /repo.git; inspect code or history with read-only git commands against it.",
            );
        }
        (false, false) => {}
    }
    prompt
}

pub(super) fn first_trailing_user_block_id(blocks: &[Block]) -> Option<BlockId> {
    let trailing = trailing_trigger_segments(blocks)?;
    blocks.get(trailing.split_idx).map(|block| block.id)
}

pub(super) fn extract_trailing_user_prompt(blocks: &[Block]) -> Option<TrailingUserPrompt> {
    let trailing = trailing_trigger_segments(blocks)?;
    Some(TrailingUserPrompt {
        split_idx: trailing.split_idx,
        latest_prompt: trailing.segments.join("\n\n"),
        attachments: trailing.attachments,
        focus: trailing.focus,
    })
}

pub(super) fn build_turn_attachments(
    workspace_dir: &Path,
    trailing: &TrailingUserPrompt,
) -> Result<Vec<TurnAttachment>, ManagerRunnerError> {
    let workspace_str = workspace_dir
        .to_str()
        .ok_or(ManagerRunnerError::InvalidPathEncoding { kind: "workspace" })?;
    let attachments_dir = Path::new(workspace_str).join(WORKSPACE_ATTACHMENTS_DIR);
    let mut out = Vec::with_capacity(trailing.attachments.len());
    for attachment in &trailing.attachments {
        if !is_single_safe_filename(&attachment.storage_name) {
            return Err(ManagerRunnerError::InvalidAttachmentName {
                name: attachment.storage_name.clone(),
            });
        }
        let full_path = attachments_dir.join(&attachment.storage_name);
        let path = full_path
            .to_str()
            .ok_or(ManagerRunnerError::InvalidPathEncoding { kind: "attachment" })?
            .to_owned();
        out.push(TurnAttachment {
            path,
            display_name: attachment.display_name.clone(),
            media_type: attachment.media_type.clone(),
            size_bytes: attachment.size_bytes,
        });
    }
    Ok(out)
}

fn is_single_safe_filename(name: &str) -> bool {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return false;
    }
    let mut components = Path::new(name).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

pub(super) fn build_turn_prompt(
    blocks: &[Block],
    trailing: &TrailingUserPrompt,
    seed: &SessionSeed,
) -> String {
    match seed {
        SessionSeed::ContinueNative => trailing.latest_prompt.clone(),
        SessionSeed::PriorTranscript => {
            let transcript = format_prior_transcript(&blocks[..trailing.split_idx]);
            if transcript.is_empty() {
                return trailing.latest_prompt.clone();
            }
            if trailing.latest_prompt.trim().is_empty() {
                format!("Here is the prior conversation history for context:\n\n{transcript}")
            } else {
                format!(
                    "Here is the prior conversation history for context:\n\n{transcript}\n\nContinue the conversation and {}:\n\n{}",
                    trailing.focus.directive(),
                    trailing.latest_prompt
                )
            }
        }
        SessionSeed::HandoffSummary(summary) => {
            if trailing.latest_prompt.trim().is_empty() {
                format!(
                    "This conversation is being handed off from a previous model session. Here is the compacted summary of the earlier conversation:\n\n{summary}"
                )
            } else {
                format!(
                    "This conversation is being handed off from a previous model session. Here is the compacted summary of the earlier conversation:\n\n{summary}\n\nContinue the conversation directly and {}:\n\n{}",
                    trailing.focus.directive(),
                    trailing.latest_prompt
                )
            }
        }
    }
}

struct TrailingTriggerSegments {
    split_idx: usize,
    segments: Vec<String>,
    attachments: Vec<StoredAttachment>,
    focus: TrailingTriggerFocus,
}

enum TrailingTriggerItem {
    UserText {
        index: usize,
        content: String,
    },
    UserAttachment {
        index: usize,
        attachment: StoredAttachment,
    },
    ScheduledWake {
        index: usize,
        formatted: String,
    },
    BoardNotification {
        index: usize,
        formatted: String,
    },
    SubagentNotification {
        index: usize,
        formatted: String,
    },
}

impl TrailingTriggerItem {
    const fn index(&self) -> usize {
        match self {
            Self::UserText { index, .. }
            | Self::UserAttachment { index, .. }
            | Self::ScheduledWake { index, .. }
            | Self::BoardNotification { index, .. }
            | Self::SubagentNotification { index, .. } => *index,
        }
    }

    const fn is_autonomous_trigger(&self) -> bool {
        matches!(
            self,
            Self::ScheduledWake { .. }
                | Self::BoardNotification { .. }
                | Self::SubagentNotification { .. }
        )
    }
}

fn collect_trailing_trigger_items(blocks: &[Block]) -> (Vec<TrailingTriggerItem>, bool) {
    let mut items = Vec::new();
    let mut preceded_by_interrupt = false;
    for (index, block) in blocks.iter().enumerate().rev() {
        if block.frontier_transparent() {
            continue;
        }
        match &block.payload {
            BlockPayload::Text {
                role: Role::User,
                content,
                ..
            } => items.push(TrailingTriggerItem::UserText {
                index,
                content: content.clone(),
            }),
            BlockPayload::Attachment {
                role: Role::User,
                attachment,
                ..
            } => items.push(TrailingTriggerItem::UserAttachment {
                index,
                attachment: attachment.clone(),
            }),
            BlockPayload::ScheduledWake {
                schedule_id,
                label,
                prompt,
                fired_at,
            } => items.push(TrailingTriggerItem::ScheduledWake {
                index,
                formatted: format_scheduled_wake(*schedule_id, label.as_deref(), prompt, *fired_at),
            }),
            BlockPayload::BoardNotification {
                from_cursor,
                to_cursor,
                event_count,
                markdown,
                delivered_at,
            } => items.push(TrailingTriggerItem::BoardNotification {
                index,
                formatted: format_board_notification(
                    *from_cursor,
                    *to_cursor,
                    *event_count,
                    markdown,
                    *delivered_at,
                ),
            }),
            BlockPayload::SubagentNotification {
                subagent_id,
                role,
                status,
                summary,
                notified_at,
            } => items.push(TrailingTriggerItem::SubagentNotification {
                index,
                formatted: format_subagent_notification(
                    *subagent_id,
                    role,
                    *status,
                    summary,
                    *notified_at,
                ),
            }),
            BlockPayload::Status {
                kind: StatusKind::Interrupted { .. },
            } => {
                preceded_by_interrupt = true;
                break;
            }
            _ => break,
        }
    }
    items.reverse();
    (items, preceded_by_interrupt)
}

fn trailing_trigger_segments(blocks: &[Block]) -> Option<TrailingTriggerSegments> {
    let (items, preceded_by_interrupt) = collect_trailing_trigger_items(blocks);
    let start = if preceded_by_interrupt {
        items
            .iter()
            .position(|item| !item.is_autonomous_trigger())?
    } else {
        0
    };
    let mut iter = items.into_iter().skip(start).peekable();
    let split_idx = iter.peek()?.index();
    let mut segments = Vec::new();
    let mut attachments = Vec::new();
    let mut has_user_message = false;
    let mut has_scheduled_wake = false;
    let mut has_board_notification = false;
    let mut has_subagent_notification = false;
    for item in iter {
        match item {
            TrailingTriggerItem::UserText { content, .. } => {
                segments.push(content);
                has_user_message = true;
            }
            TrailingTriggerItem::UserAttachment { attachment, .. } => {
                attachments.push(attachment);
                has_user_message = true;
            }
            TrailingTriggerItem::ScheduledWake { formatted, .. } => {
                segments.push(formatted);
                has_scheduled_wake = true;
            }
            TrailingTriggerItem::BoardNotification { formatted, .. } => {
                segments.push(formatted);
                has_board_notification = true;
            }
            TrailingTriggerItem::SubagentNotification { formatted, .. } => {
                segments.push(formatted);
                has_subagent_notification = true;
            }
        }
    }
    let focus = if has_user_message {
        TrailingTriggerFocus::UserMessage
    } else {
        match (
            has_scheduled_wake,
            has_board_notification,
            has_subagent_notification,
        ) {
            (true, true, true) => TrailingTriggerFocus::AllAutonomousTriggers,
            (true, true, false) => TrailingTriggerFocus::ScheduledWakeAndBoardNotification,
            (true, false, true) => TrailingTriggerFocus::ScheduledWakeAndSubagentNotification,
            (false, true, true) => TrailingTriggerFocus::BoardAndSubagentNotification,
            (false, true, false) => TrailingTriggerFocus::BoardNotification,
            (false, false, true) => TrailingTriggerFocus::SubagentNotification,
            (true | false, false, false) => TrailingTriggerFocus::ScheduledWake,
        }
    };
    Some(TrailingTriggerSegments {
        split_idx,
        segments,
        attachments,
        focus,
    })
}

fn format_utc_timestamp(fired_at_ms: i64) -> String {
    OffsetDateTime::from_unix_timestamp(fired_at_ms.div_euclid(1_000))
        .ok()
        .and_then(|dt| dt.format(&Rfc3339).ok())
        .unwrap_or_else(|| format!("{fired_at_ms}ms"))
}

fn format_scheduled_wake(
    schedule_id: Option<ScheduleId>,
    label: Option<&str>,
    prompt: &str,
    fired_at: i64,
) -> String {
    let mut header = String::from("[Scheduled wake");
    if let Some(id) = schedule_id {
        header.push_str(" #");
        header.push_str(&id.to_string());
    }
    if let Some(name) = label.map(str::trim).filter(|value| !value.is_empty()) {
        header.push_str(" (");
        header.push_str(name);
        header.push(')');
    }
    header.push_str(" at ");
    header.push_str(&format_utc_timestamp(fired_at));
    header.push(']');
    let trimmed = prompt.trim();
    if trimmed.is_empty() {
        header
    } else {
        format!("{header}\n{trimmed}")
    }
}

fn format_board_notification(
    from_cursor: i64,
    to_cursor: i64,
    event_count: u32,
    markdown: &str,
    delivered_at: i64,
) -> String {
    let header = format!(
        "[Board notification — {event_count} change(s), cursors #{from_cursor}..#{to_cursor} at {}]",
        format_utc_timestamp(delivered_at)
    );
    let trimmed = markdown.trim();
    if trimmed.is_empty() {
        header
    } else {
        format!("{header}\n\n{trimmed}")
    }
}

pub(crate) fn format_subagent_notification(
    subagent_id: Option<SubagentId>,
    role: &str,
    status: SubagentStatus,
    summary: &str,
    notified_at: i64,
) -> String {
    let mut header = String::from("[Subagent");
    if let Some(id) = subagent_id {
        header.push_str(" #");
        header.push_str(&id.to_string());
    }
    let trimmed_role = role.trim();
    if !trimmed_role.is_empty() {
        header.push_str(" (");
        header.push_str(trimmed_role);
        header.push(')');
    }
    header.push(' ');
    header.push_str(status.as_str());
    header.push_str(" at ");
    header.push_str(&format_utc_timestamp(notified_at));
    header.push(']');

    let mut lines = vec![header];
    let trimmed_summary = summary.trim();
    if !trimmed_summary.is_empty() {
        lines.push(trimmed_summary.to_owned());
    }
    if status == SubagentStatus::Completed
        && let Some(id) = subagent_id
    {
        lines.push(format!(
            "Call subagent_get_result with subagent_id={id} to read the full submitted output."
        ));
    }
    lines.join("\n")
}

fn format_prior_transcript(blocks: &[Block]) -> String {
    let mut parts = Vec::new();
    for block in blocks {
        if !block.frontend_visible {
            continue;
        }
        match &block.payload {
            BlockPayload::Text {
                role: Role::User,
                content,
                ..
            } if !content.trim().is_empty() => {
                parts.push(format!("User:\n{}", content.trim()));
            }
            BlockPayload::Attachment {
                role: Role::User,
                attachment,
                ..
            } => {
                parts.push(format!(
                    "User:\n[Attached file: {} ({}, {} bytes) at {}/{}]",
                    attachment.display_name,
                    attachment.media_type,
                    attachment.size_bytes,
                    WORKSPACE_ATTACHMENTS_DIR,
                    attachment.storage_name
                ));
            }
            BlockPayload::Text {
                role: Role::Assistant,
                content,
                ..
            } if !content.trim().is_empty() => {
                parts.push(format!("Assistant:\n{}", content.trim()));
            }
            BlockPayload::ScheduledWake {
                schedule_id,
                label,
                prompt,
                fired_at,
            } => {
                parts.push(format_scheduled_wake(
                    *schedule_id,
                    label.as_deref(),
                    prompt,
                    *fired_at,
                ));
            }
            BlockPayload::BoardNotification {
                from_cursor,
                to_cursor,
                event_count,
                markdown,
                delivered_at,
            } => {
                parts.push(format_board_notification(
                    *from_cursor,
                    *to_cursor,
                    *event_count,
                    markdown,
                    *delivered_at,
                ));
            }
            BlockPayload::SubagentNotification {
                subagent_id,
                role,
                status,
                summary,
                notified_at,
            } => {
                parts.push(format_subagent_notification(
                    *subagent_id,
                    role,
                    *status,
                    summary,
                    *notified_at,
                ));
            }
            _ => {}
        }
    }
    parts.join("\n\n")
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fmt;
    use std::fs;
    use std::path::PathBuf;

    use beamshift_confined_fs::resolve_existing_path;
    use beamshift_contracts::{HarnessId, InvalidHarnessId};
    use beamshift_core::project::{Project, ProjectId, ProjectSourceKind};
    use beamshift_core::worktree::{ProjectWorktree, WorktreeId};
    use beamshift_harness::HarnessLayerError;
    use uuid::Uuid;

    use super::super::error::ManagerRunnerError;
    use super::{manager_system_prompt, resolve_project_dir};
    use crate::fs_browse::{FsBrowseError, validate_project_directory};
    use crate::harness_policy::test_support::test_harness_policy;
    use crate::manager_vm::{ProjectMountDir, validate_project_mount, validate_project_mount_dir};

    #[derive(Debug)]
    enum PromptTestError {
        Io(std::io::Error),
        Browse(FsBrowseError),
        Layer(HarnessLayerError),
        InvalidId(InvalidHarnessId),
        Runner(Box<ManagerRunnerError>),
        MissingTrailingPrompt,
    }

    impl fmt::Display for PromptTestError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Io(err) => err.fmt(formatter),
                Self::Browse(err) => err.fmt(formatter),
                Self::Layer(err) => err.fmt(formatter),
                Self::InvalidId(err) => err.fmt(formatter),
                Self::Runner(err) => err.fmt(formatter),
                Self::MissingTrailingPrompt => formatter.write_str("expected trailing user prompt"),
            }
        }
    }

    impl Error for PromptTestError {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            match self {
                Self::Io(err) => Some(err),
                Self::Browse(err) => Some(err),
                Self::Layer(err) => Some(err),
                Self::InvalidId(err) => Some(err),
                Self::Runner(err) => Some(err),
                Self::MissingTrailingPrompt => None,
            }
        }
    }

    impl From<std::io::Error> for PromptTestError {
        fn from(err: std::io::Error) -> Self {
            Self::Io(err)
        }
    }

    impl From<FsBrowseError> for PromptTestError {
        fn from(err: FsBrowseError) -> Self {
            Self::Browse(err)
        }
    }

    impl From<HarnessLayerError> for PromptTestError {
        fn from(err: HarnessLayerError) -> Self {
            Self::Layer(err)
        }
    }

    impl From<InvalidHarnessId> for PromptTestError {
        fn from(err: InvalidHarnessId) -> Self {
            Self::InvalidId(err)
        }
    }

    impl From<ManagerRunnerError> for PromptTestError {
        fn from(err: ManagerRunnerError) -> Self {
            Self::Runner(Box::new(err))
        }
    }

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(prefix: &str) -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
            fs::create_dir_all(&path)?;
            Ok(Self { path })
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.path) {
                tracing::warn!(
                    path = %self.path.display(),
                    %err,
                    "failed to clean up test temp directory"
                );
            }
        }
    }

    fn local_project(root: &str) -> Project {
        Project {
            id: ProjectId::new("proj-test"),
            name: String::from("Test"),
            root_path: root.to_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn manager_system_prompt_matches_mount_flags_without_host_paths() {
        let none = manager_system_prompt(false, false);
        assert!(!none.contains("/project"));
        assert!(!none.contains("/repo.git"));
        assert!(!none.contains("/home/"));
        assert!(!none.contains("/tmp/"));
        assert!(none.contains("out of `recorded`"));
        assert!(none.contains("back into `recorded`"));
        assert!(none.contains("only the user promotes `recorded` tasks to `ready`"));
        assert!(none.contains("shelves tasks into `recorded`"));
        assert!(none.contains("scoped exclusively to this single conversation"));
        assert!(none.contains("not visible to other Project Manager chats or coding agents"));
        assert!(none.contains("board_attach_draft"));
        assert!(none.contains("board_list_drafts"));
        assert!(none.contains("board_get_draft"));
        assert!(none.contains("board_add_snippet"));
        assert!(none.contains("board_delete_snippet"));
        assert!(none.contains("local workspace file path"));
        assert!(none.contains("subagent_list_models"));
        assert!(none.contains("subagent_spawn"));
        assert!(none.contains("subagent_send_message"));
        assert!(none.contains("subagent_stop"));
        assert!(none.contains("subagent_list"));
        assert!(none.contains("subagent_get_result"));
        assert!(none.contains("Do not run host commands"));

        let git_only = manager_system_prompt(true, false);
        assert!(!git_only.contains("/project"));
        assert!(git_only.contains("/repo.git"));
        assert!(!git_only.contains("primary default-branch worktree"));
        assert!(!git_only.contains("/home/"));
        assert!(!git_only.contains("/tmp/"));

        let project_only = manager_system_prompt(false, true);
        assert!(project_only.contains("/project"));
        assert!(project_only.contains("local working tree"));
        assert!(!project_only.contains("/repo.git"));
        assert!(!project_only.contains("/home/"));
        assert!(!project_only.contains("/tmp/"));

        let both = manager_system_prompt(true, true);
        assert!(both.contains("/project"));
        assert!(
            both.contains("read-only checkout of the project's primary default-branch worktree")
        );
        assert!(both.contains("/repo.git"));
        assert!(both.contains("run read-only git commands against /repo.git"));
        assert!(both.contains("/project/.git"));
        assert!(!both.contains("local working tree"));
        assert!(!both.contains("/home/"));
        assert!(!both.contains("/tmp/"));
    }

    #[test]
    fn project_mount_validation_blocks_data_dir_overlap_and_control_chars()
    -> Result<(), PromptTestError> {
        let base = TempDirGuard::new("beamshift-prompt-test")?;
        let data_dir = base.path.join("data");
        let sessions_dir = data_dir.join("sessions");
        let sibling_project = base.path.join("repo");
        fs::create_dir_all(&sessions_dir)?;
        fs::create_dir_all(&sibling_project)?;

        let expected_sibling = resolve_existing_path(&sibling_project)?;
        assert_eq!(
            resolve_project_dir(&local_project(&sibling_project.to_string_lossy()), None),
            Some(ProjectMountDir::Local(sibling_project.clone()))
        );
        assert_eq!(resolve_project_dir(&local_project("   "), None), None);

        let mut managed = local_project(&sibling_project.to_string_lossy());
        managed.source_kind = ProjectSourceKind::ManagedGit;
        assert_eq!(resolve_project_dir(&managed, None), None);

        let managed_wt_id = WorktreeId::new("wt-primary");
        let managed_wt_dir = data_dir
            .join("worktrees")
            .join(managed.id.as_str())
            .join(managed_wt_id.as_str());
        fs::create_dir_all(&managed_wt_dir)?;
        let expected_managed_wt = resolve_existing_path(&managed_wt_dir)?;
        let primary_wt = ProjectWorktree {
            id: managed_wt_id.clone(),
            project_id: managed.id.clone(),
            name: String::from("main"),
            branch: Some(String::from("main")),
            path: managed_wt_dir.to_string_lossy().into_owned(),
            is_primary: true,
            created_at: 0,
            updated_at: 0,
        };
        let resolved_managed = resolve_project_dir(&managed, Some(&primary_wt));
        assert_eq!(
            resolved_managed,
            Some(ProjectMountDir::ManagedWorktree {
                worktree_id: managed_wt_id.clone(),
                path: managed_wt_dir.clone(),
            })
        );
        assert_eq!(
            resolved_managed
                .as_ref()
                .and_then(|dir| validate_project_mount(dir, &managed.id, &data_dir)),
            Some(expected_managed_wt)
        );

        let escaped_managed = ProjectMountDir::ManagedWorktree {
            worktree_id: managed_wt_id,
            path: sessions_dir.clone(),
        };
        assert_eq!(
            validate_project_mount(&escaped_managed, &managed.id, &data_dir),
            None
        );

        let mut non_primary_wt = primary_wt.clone();
        non_primary_wt.is_primary = false;
        assert_eq!(resolve_project_dir(&managed, Some(&non_primary_wt)), None);

        let mut missing_wt = primary_wt;
        missing_wt.path = data_dir
            .join("worktrees")
            .join("missing")
            .to_string_lossy()
            .into_owned();
        assert_eq!(resolve_project_dir(&managed, Some(&missing_wt)), None);

        assert_eq!(
            validate_project_mount_dir(&sibling_project, &data_dir),
            Some(expected_sibling.clone())
        );

        assert_eq!(validate_project_mount_dir(&data_dir, &data_dir), None);
        assert_eq!(validate_project_mount_dir(&sessions_dir, &data_dir), None);
        assert_eq!(validate_project_mount_dir(&base.path, &data_dir), None);

        let missing_data_dir = resolve_existing_path(&base.path)?.join("future-data");
        assert_eq!(
            validate_project_mount_dir(&base.path, &missing_data_dir),
            None
        );

        assert_eq!(
            validate_project_mount_dir(std::path::Path::new("relative/repo"), &data_dir),
            None
        );

        for bad in ["/tmp/a\tb", "/tmp/a\nb", "/tmp/a\rb", "/tmp/a\0b"] {
            assert_eq!(
                validate_project_mount_dir(std::path::Path::new(bad), &data_dir),
                None
            );
            assert!(matches!(
                validate_project_directory(bad, &data_dir),
                Err(FsBrowseError::InvalidPath)
            ));
        }

        let validated = validate_project_directory(&sibling_project.to_string_lossy(), &data_dir)?;
        assert_eq!(PathBuf::from(validated), expected_sibling);
        Ok(())
    }

    #[test]
    fn harness_consent_revoked_pinned_session_returns_consent_required()
    -> Result<(), PromptTestError> {
        use beamshift_core::ledger::{
            Block, BlockId, BlockPayload, Conversation, ConversationId, ConversationKind,
            ReasoningEffort,
        };
        use beamshift_core::manager_catalog::CatalogModel;
        use beamshift_core::manager_session::{HarnessSessionId, ManagerSessionRecord};

        use super::super::TurnContext;
        use super::resolve_turn_config;

        let harnesses = test_harness_policy()?;
        let cc = HarnessId::parse("cc")?;
        let pi = HarnessId::parse("pi")?;
        let removed = HarnessId::parse("removed-harness")?;

        let ctx = TurnContext {
            conversation: Conversation {
                id: ConversationId::new(1),
                project_id: ProjectId::new("proj-test"),
                kind: ConversationKind::Manager,
                parent_id: None,
                inherited_block_count: 0,
                last_processed_block_id: 0,
                created_at: 0,
                board_notifications_enabled: false,
                board_notifications_cursor: 0,
            },
            blocks: Vec::new(),
            git_dir: None,
            project_dir: None,
            existing_session: Some(ManagerSessionRecord {
                conversation_id: ConversationId::new(1),
                harness: cc.clone(),
                harness_session_id: Some(HarnessSessionId::new("cc-sess-1")),
                vm_id: None,
                updated_at: 0,
            }),
            parent_session: None,
            parent_last_block_id: None,
            allowed_harnesses: vec![pi.clone()],
            models: vec![CatalogModel {
                harness: pi.clone(),
                id: String::from("pi-default"),
                name: String::from("Pi Default"),
                context: None,
                default_effort: ReasoningEffort::Medium,
                supported_efforts: vec![ReasoningEffort::Medium],
            }],
        };

        let result = resolve_turn_config(&harnesses, &ctx);
        assert!(matches!(
            result,
            Err(ManagerRunnerError::HarnessConsentRequired { ref harness, ref display_name })
                if harness == &cc && display_name == harnesses.display_name(&cc)
        ));

        let removed_config_ctx = TurnContext {
            blocks: vec![Block {
                id: BlockId::new(1),
                created_at: 1,
                frontend_visible: false,
                payload: BlockPayload::ConversationConfig {
                    harness: removed.as_str().to_owned(),
                    model: String::from("legacy-model"),
                    reasoning_effort: ReasoningEffort::Medium,
                },
            }],
            existing_session: None,
            ..ctx
        };
        let removed_result = resolve_turn_config(&harnesses, &removed_config_ctx);
        assert!(matches!(
            removed_result,
            Err(ManagerRunnerError::UnknownHarness { ref harness }) if harness == &removed
        ));

        let removed_session_ctx = TurnContext {
            blocks: Vec::new(),
            existing_session: Some(ManagerSessionRecord {
                conversation_id: ConversationId::new(1),
                harness: removed.clone(),
                harness_session_id: Some(HarnessSessionId::new("removed-sess-1")),
                vm_id: None,
                updated_at: 0,
            }),
            ..removed_config_ctx
        };
        let removed_session_result = resolve_turn_config(&harnesses, &removed_session_ctx);
        assert!(matches!(
            removed_session_result,
            Err(ManagerRunnerError::UnknownHarness { ref harness }) if harness == &removed
        ));
        Ok(())
    }

    #[test]
    fn compacted_status_is_transparent_to_trailing_prompt_and_ignored_in_transcript()
    -> Result<(), PromptTestError> {
        use beamshift_core::ledger::{
            Block, BlockId, BlockPayload, CompactionCause, Role, StatusKind,
        };

        use super::{SessionSeed, build_turn_prompt, extract_trailing_user_prompt};

        let pi = HarnessId::parse("pi")?;

        let blocks = vec![
            Block {
                id: BlockId::new(1),
                created_at: 1,
                frontend_visible: true,
                payload: BlockPayload::Text {
                    role: Role::User,
                    content: String::from("earlier question"),
                    queued_from: None,
                },
            },
            Block {
                id: BlockId::new(2),
                created_at: 2,
                frontend_visible: true,
                payload: BlockPayload::Status {
                    kind: StatusKind::Compacted {
                        cause: CompactionCause::Automatic,
                    },
                },
            },
            Block {
                id: BlockId::new(3),
                created_at: 3,
                frontend_visible: true,
                payload: BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("earlier answer"),
                    queued_from: None,
                },
            },
            Block {
                id: BlockId::new(4),
                created_at: 4,
                frontend_visible: true,
                payload: BlockPayload::Text {
                    role: Role::User,
                    content: String::from("latest prompt"),
                    queued_from: None,
                },
            },
            Block {
                id: BlockId::new(5),
                created_at: 5,
                frontend_visible: true,
                payload: BlockPayload::Status {
                    kind: StatusKind::Compacted {
                        cause: CompactionCause::Handoff { from_harness: pi },
                    },
                },
            },
        ];

        let trailing =
            extract_trailing_user_prompt(&blocks).ok_or(PromptTestError::MissingTrailingPrompt)?;
        let prompt = build_turn_prompt(&blocks, &trailing, &SessionSeed::PriorTranscript);
        assert!(prompt.contains("earlier question"));
        assert!(prompt.contains("earlier answer"));
        assert!(prompt.contains("latest prompt"));
        assert!(!prompt.contains("automatic"));
        assert!(!prompt.contains("handoff"));
        Ok(())
    }

    #[test]
    fn extracts_trailing_user_attachments_and_projects_prior_attachment_transcript()
    -> Result<(), PromptTestError> {
        use std::path::Path;

        use beamshift_core::attachment::StoredAttachment;
        use beamshift_core::ledger::{Block, BlockId, BlockPayload, Role};

        use super::{
            SessionSeed, build_turn_attachments, build_turn_prompt, extract_trailing_user_prompt,
            first_trailing_user_block_id,
        };

        let earlier_att = StoredAttachment {
            storage_name: String::from("old.pdf"),
            display_name: String::from("old.pdf"),
            media_type: String::from("application/pdf"),
            size_bytes: 1024,
        };
        let latest_att = StoredAttachment {
            storage_name: String::from("screen-abcd1234.png"),
            display_name: String::from("screen.png"),
            media_type: String::from("image/png"),
            size_bytes: 4096,
        };
        let blocks = vec![
            Block {
                id: BlockId::new(1),
                created_at: 1,
                frontend_visible: true,
                payload: BlockPayload::Attachment {
                    role: Role::User,
                    attachment: earlier_att,
                    queued_from: None,
                },
            },
            Block {
                id: BlockId::new(2),
                created_at: 2,
                frontend_visible: true,
                payload: BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("reviewed pdf"),
                    queued_from: None,
                },
            },
            Block {
                id: BlockId::new(3),
                created_at: 3,
                frontend_visible: true,
                payload: BlockPayload::Attachment {
                    role: Role::User,
                    attachment: latest_att,
                    queued_from: None,
                },
            },
        ];

        assert_eq!(first_trailing_user_block_id(&blocks), Some(BlockId::new(3)));
        let trailing =
            extract_trailing_user_prompt(&blocks).ok_or(PromptTestError::MissingTrailingPrompt)?;
        assert_eq!(
            build_turn_prompt(&blocks, &trailing, &SessionSeed::ContinueNative),
            ""
        );
        let turn_atts = build_turn_attachments(Path::new("/workspace/conv-9"), &trailing)?;
        assert_eq!(turn_atts.len(), 1);
        assert_eq!(
            turn_atts[0].path,
            "/workspace/conv-9/attachments/screen-abcd1234.png"
        );
        assert_eq!(turn_atts[0].display_name, "screen.png");
        assert_eq!(turn_atts[0].media_type, "image/png");
        assert_eq!(turn_atts[0].size_bytes, 4096);

        let transcript_prompt =
            build_turn_prompt(&blocks, &trailing, &SessionSeed::PriorTranscript);
        assert!(transcript_prompt.contains("old.pdf"));
        assert!(transcript_prompt.contains("attachments/old.pdf"));
        assert!(transcript_prompt.contains("reviewed pdf"));
        assert!(!transcript_prompt.contains("screen-abcd1234.png"));
        assert!(!transcript_prompt.contains("respond to the attached files"));

        let handoff_prompt = build_turn_prompt(
            &blocks,
            &trailing,
            &SessionSeed::HandoffSummary(String::from("summary text")),
        );
        assert!(handoff_prompt.contains("summary text"));
        assert!(!handoff_prompt.contains("respond to the attached files"));
        Ok(())
    }

    #[test]
    fn build_turn_attachments_rejects_unsafe_names_and_non_utf8_workspace() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        use std::path::Path;

        use beamshift_core::attachment::StoredAttachment;

        use super::super::error::ManagerRunnerError;
        use super::{TrailingTriggerFocus, TrailingUserPrompt, build_turn_attachments};

        let make_trailing = |storage_name: &str| TrailingUserPrompt {
            split_idx: 0,
            latest_prompt: String::new(),
            attachments: vec![StoredAttachment {
                storage_name: storage_name.to_owned(),
                display_name: String::from("file.png"),
                media_type: String::from("image/png"),
                size_bytes: 12,
            }],
            focus: TrailingTriggerFocus::UserMessage,
        };

        for bad in [
            "",
            ".",
            "..",
            "../secret.png",
            "sub/file.png",
            "sub\\file.png",
            "bad\0.png",
        ] {
            let err = build_turn_attachments(Path::new("/workspace/conv-1"), &make_trailing(bad));
            assert!(
                matches!(err, Err(ManagerRunnerError::InvalidAttachmentName { .. })),
                "expected InvalidAttachmentName for {bad:?}"
            );
        }

        let non_utf8_workspace =
            PathBuf::from(OsString::from_vec(vec![b'/', b't', b'm', b'p', b'/', 0xFF]));
        let err = build_turn_attachments(&non_utf8_workspace, &make_trailing("valid.png"));
        assert!(matches!(
            err,
            Err(ManagerRunnerError::InvalidPathEncoding { kind: "workspace" })
        ));
    }

    #[test]
    fn scheduled_wake_builds_framed_trailing_prompt_and_distinct_prior_transcript()
    -> Result<(), PromptTestError> {
        use beamshift_core::ledger::{Block, BlockId, BlockPayload, Role};
        use beamshift_core::schedule::ScheduleId;

        use super::{
            SessionSeed, build_turn_prompt, extract_trailing_user_prompt,
            first_trailing_user_block_id,
        };

        let earlier_fired_at = 1_765_827_758_000;
        let latest_fired_at = 1_765_831_358_000;
        let blocks = vec![
            Block {
                id: BlockId::new(1),
                created_at: 1,
                frontend_visible: true,
                payload: BlockPayload::ScheduledWake {
                    schedule_id: Some(ScheduleId::new(4)),
                    label: Some(String::from("Nightly triage")),
                    prompt: String::from("Audit failing jobs"),
                    fired_at: earlier_fired_at,
                },
            },
            Block {
                id: BlockId::new(2),
                created_at: 2,
                frontend_visible: true,
                payload: BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("All jobs green."),
                    queued_from: None,
                },
            },
            Block {
                id: BlockId::new(3),
                created_at: 3,
                frontend_visible: true,
                payload: BlockPayload::ScheduledWake {
                    schedule_id: Some(ScheduleId::new(7)),
                    label: Some(String::from("Deploy watch")),
                    prompt: String::from("Verify rollout metrics"),
                    fired_at: latest_fired_at,
                },
            },
        ];

        assert_eq!(first_trailing_user_block_id(&blocks), Some(BlockId::new(3)));
        let trailing =
            extract_trailing_user_prompt(&blocks).ok_or(PromptTestError::MissingTrailingPrompt)?;
        let native = build_turn_prompt(&blocks, &trailing, &SessionSeed::ContinueNative);
        assert_eq!(
            native,
            "[Scheduled wake #7 (Deploy watch) at 2025-12-15T20:42:38Z]\nVerify rollout metrics"
        );
        assert!(!native.starts_with("User:"));

        let prior = build_turn_prompt(&blocks, &trailing, &SessionSeed::PriorTranscript);
        assert!(prior.contains(
            "[Scheduled wake #4 (Nightly triage) at 2025-12-15T19:42:38Z]\nAudit failing jobs"
        ));
        assert!(prior.contains("Assistant:\nAll jobs green."));
        assert!(prior.contains("handle the latest scheduled wake"));
        assert!(!prior.contains("User:\nAudit failing jobs"));
        assert!(!prior.contains("latest user message"));

        let handoff = build_turn_prompt(
            &blocks,
            &trailing,
            &SessionSeed::HandoffSummary(String::from("Earlier work summary")),
        );
        assert!(handoff.contains("handle the latest scheduled wake"));
        assert!(handoff.contains("[Scheduled wake #7 (Deploy watch) at 2025-12-15T20:42:38Z]"));
        assert!(!handoff.contains("latest user message"));
        Ok(())
    }

    fn make_visible_block(
        id: i64,
        payload: beamshift_core::ledger::BlockPayload,
    ) -> beamshift_core::ledger::Block {
        beamshift_core::ledger::Block {
            id: beamshift_core::ledger::BlockId::new(id),
            created_at: id,
            frontend_visible: true,
            payload,
        }
    }

    fn make_wake_block(id: i64, schedule_id: i64, prompt: &str) -> beamshift_core::ledger::Block {
        make_visible_block(
            id,
            beamshift_core::ledger::BlockPayload::ScheduledWake {
                schedule_id: Some(beamshift_core::schedule::ScheduleId::new(schedule_id)),
                label: None,
                prompt: prompt.to_owned(),
                fired_at: 1_765_831_358_000,
            },
        )
    }

    fn make_text_block(
        id: i64,
        role: beamshift_core::ledger::Role,
        content: &str,
    ) -> beamshift_core::ledger::Block {
        make_visible_block(
            id,
            beamshift_core::ledger::BlockPayload::Text {
                role,
                content: content.to_owned(),
                queued_from: None,
            },
        )
    }

    #[test]
    fn interrupted_drops_held_back_scheduled_wakes_until_user_resumes()
    -> Result<(), PromptTestError> {
        use beamshift_core::ledger::{BlockId, BlockPayload, Role, StatusKind};

        use super::{
            SessionSeed, TrailingTriggerFocus, build_turn_prompt, extract_trailing_user_prompt,
            first_trailing_user_block_id,
        };

        let interrupted = make_visible_block(
            2,
            BlockPayload::Status {
                kind: StatusKind::Interrupted { detail: None },
            },
        );
        let wake_only_after_stop = vec![
            make_text_block(1, Role::User, "initial"),
            interrupted.clone(),
            make_wake_block(3, 1, "suppressed wake"),
        ];
        assert!(extract_trailing_user_prompt(&wake_only_after_stop).is_none());
        assert_eq!(first_trailing_user_block_id(&wake_only_after_stop), None);

        let resumed_after_suppressed_wake = vec![
            wake_only_after_stop[0].clone(),
            interrupted,
            wake_only_after_stop[2].clone(),
            make_text_block(4, Role::User, "resume"),
        ];
        assert_eq!(
            first_trailing_user_block_id(&resumed_after_suppressed_wake),
            Some(BlockId::new(4))
        );
        let trailing_resumed = extract_trailing_user_prompt(&resumed_after_suppressed_wake)
            .ok_or(PromptTestError::MissingTrailingPrompt)?;
        assert_eq!(trailing_resumed.split_idx, 3);
        assert_eq!(trailing_resumed.focus, TrailingTriggerFocus::UserMessage);
        assert_eq!(
            build_turn_prompt(
                &resumed_after_suppressed_wake,
                &trailing_resumed,
                &SessionSeed::ContinueNative
            ),
            "resume"
        );
        Ok(())
    }

    #[test]
    fn post_resume_and_uninterrupted_scheduled_wakes_remain_in_trailing_prompt()
    -> Result<(), PromptTestError> {
        use beamshift_core::ledger::{BlockId, BlockPayload, Role, StatusKind};

        use super::{
            SessionSeed, TrailingTriggerFocus, build_turn_prompt, extract_trailing_user_prompt,
            first_trailing_user_block_id,
        };

        let post_resume_wake = vec![
            make_text_block(1, Role::User, "initial"),
            make_visible_block(
                2,
                BlockPayload::Status {
                    kind: StatusKind::Interrupted { detail: None },
                },
            ),
            make_text_block(3, Role::User, "resume"),
            make_wake_block(4, 2, "post-resume wake"),
        ];
        assert_eq!(
            first_trailing_user_block_id(&post_resume_wake),
            Some(BlockId::new(3))
        );
        let trailing_post_resume = extract_trailing_user_prompt(&post_resume_wake)
            .ok_or(PromptTestError::MissingTrailingPrompt)?;
        assert_eq!(trailing_post_resume.split_idx, 2);
        assert_eq!(
            trailing_post_resume.focus,
            TrailingTriggerFocus::UserMessage
        );
        let post_resume_prompt = build_turn_prompt(
            &post_resume_wake,
            &trailing_post_resume,
            &SessionSeed::ContinueNative,
        );
        assert!(post_resume_prompt.contains("resume"));
        assert!(post_resume_prompt.contains("post-resume wake"));

        let wake_then_user_after_assistant = vec![
            make_text_block(1, Role::User, "initial"),
            make_text_block(2, Role::Assistant, "done"),
            make_wake_block(3, 3, "active wake"),
            make_text_block(4, Role::User, "follow up"),
        ];
        assert_eq!(
            first_trailing_user_block_id(&wake_then_user_after_assistant),
            Some(BlockId::new(3))
        );
        let trailing_both = extract_trailing_user_prompt(&wake_then_user_after_assistant)
            .ok_or(PromptTestError::MissingTrailingPrompt)?;
        assert_eq!(trailing_both.split_idx, 2);
        assert_eq!(trailing_both.focus, TrailingTriggerFocus::UserMessage);
        let both_prompt = build_turn_prompt(
            &wake_then_user_after_assistant,
            &trailing_both,
            &SessionSeed::ContinueNative,
        );
        assert!(both_prompt.contains("active wake"));
        assert!(both_prompt.contains("follow up"));
        Ok(())
    }

    #[test]
    fn format_utc_timestamp_uses_rfc3339_and_falls_back_on_out_of_range_years() {
        use super::format_utc_timestamp;

        assert_eq!(
            format_utc_timestamp(1_765_831_358_789),
            "2025-12-15T20:42:38Z"
        );
        assert_eq!(format_utc_timestamp(-1_000), "1969-12-31T23:59:59Z");
        assert_eq!(
            format_utc_timestamp(5_000_000_000_000),
            "2128-06-11T08:53:20Z"
        );
        assert_eq!(
            format_utc_timestamp(-70_000_000_000_000),
            "-70000000000000ms"
        );
        assert_eq!(format_utc_timestamp(i64::MAX), format!("{}ms", i64::MAX));
    }

    fn make_board_notification_block(
        id: i64,
        from_cursor: i64,
        to_cursor: i64,
        event_count: u32,
        markdown: &str,
        delivered_at: i64,
    ) -> beamshift_core::ledger::Block {
        make_visible_block(
            id,
            beamshift_core::ledger::BlockPayload::BoardNotification {
                from_cursor,
                to_cursor,
                event_count,
                markdown: markdown.to_owned(),
                delivered_at,
            },
        )
    }

    #[test]
    fn board_notification_builds_trailing_prompt_prior_transcript_and_respects_interrupts()
    -> Result<(), PromptTestError> {
        use beamshift_core::ledger::{BlockId, BlockPayload, Role, StatusKind};

        use super::{
            SessionSeed, TrailingTriggerFocus, build_turn_prompt, extract_trailing_user_prompt,
            first_trailing_user_block_id,
        };

        let blocks = vec![
            make_board_notification_block(
                1,
                1,
                2,
                1,
                "### Board update (1 change, cursor #2)\n- [#2] Earlier comment",
                1_765_827_758_000,
            ),
            make_text_block(2, Role::Assistant, "Reviewed earlier comment."),
            make_board_notification_block(
                3,
                2,
                5,
                2,
                "### Board update (2 changes, cursor #5)\n- [#5] Latest comment",
                1_765_831_358_000,
            ),
        ];

        assert_eq!(first_trailing_user_block_id(&blocks), Some(BlockId::new(3)));
        let trailing =
            extract_trailing_user_prompt(&blocks).ok_or(PromptTestError::MissingTrailingPrompt)?;
        assert_eq!(trailing.focus, TrailingTriggerFocus::BoardNotification);

        let native = build_turn_prompt(&blocks, &trailing, &SessionSeed::ContinueNative);
        assert_eq!(
            native,
            "[Board notification — 2 change(s), cursors #2..#5 at 2025-12-15T20:42:38Z]\n\n### Board update (2 changes, cursor #5)\n- [#5] Latest comment"
        );

        let prior = build_turn_prompt(&blocks, &trailing, &SessionSeed::PriorTranscript);
        assert!(prior.contains(
            "[Board notification — 1 change(s), cursors #1..#2 at 2025-12-15T19:42:38Z]"
        ));
        assert!(prior.contains("Assistant:\nReviewed earlier comment."));
        assert!(
            prior.contains("Continue the conversation and handle the latest board update:\n\n")
        );

        let handoff = build_turn_prompt(
            &blocks,
            &trailing,
            &SessionSeed::HandoffSummary(String::from("Summary")),
        );
        assert!(handoff.contains(
            "Continue the conversation directly and handle the latest board update:\n\n"
        ));

        let combined = vec![
            make_text_block(1, Role::Assistant, "Ready."),
            make_text_block(2, Role::User, "Please check this too"),
            make_board_notification_block(
                3,
                5,
                6,
                1,
                "### Board update (1 change, cursor #6)",
                1_765_831_358_000,
            ),
        ];
        let trailing_combined = extract_trailing_user_prompt(&combined)
            .ok_or(PromptTestError::MissingTrailingPrompt)?;
        assert_eq!(trailing_combined.focus, TrailingTriggerFocus::UserMessage);
        let combined_prompt =
            build_turn_prompt(&combined, &trailing_combined, &SessionSeed::ContinueNative);
        assert!(combined_prompt.contains("Please check this too"));
        assert!(combined_prompt.contains("[Board notification — 1 change(s), cursors #5..#6"));

        let interrupted_only = vec![
            make_text_block(1, Role::User, "initial"),
            make_visible_block(
                2,
                BlockPayload::Status {
                    kind: StatusKind::Interrupted { detail: None },
                },
            ),
            make_board_notification_block(
                3,
                6,
                7,
                1,
                "### Board update (1 change, cursor #7)",
                1_765_831_358_000,
            ),
        ];
        assert!(extract_trailing_user_prompt(&interrupted_only).is_none());
        assert_eq!(first_trailing_user_block_id(&interrupted_only), None);
        Ok(())
    }

    #[test]
    fn custom_model_slug_resolves_for_active_turn_and_prior_harness_handoff()
    -> Result<(), PromptTestError> {
        use beamshift_contracts::ReasoningEffortLevel;
        use beamshift_core::ledger::{
            Block, BlockId, BlockPayload, Conversation, ConversationId, ConversationKind,
            ReasoningEffort,
        };

        use super::super::TurnContext;
        use super::{resolve_prior_harness_config, resolve_turn_config};

        let harnesses = test_harness_policy()?;
        let cc = HarnessId::parse("cc")?;
        let slug = "deepseek/deepseek-v4.1-flash-1214";

        let ctx = TurnContext {
            conversation: Conversation {
                id: ConversationId::new(1),
                project_id: ProjectId::new("proj-test"),
                kind: ConversationKind::Manager,
                parent_id: None,
                inherited_block_count: 0,
                last_processed_block_id: 0,
                created_at: 0,
                board_notifications_enabled: false,
                board_notifications_cursor: 0,
            },
            blocks: vec![Block {
                id: BlockId::new(1),
                created_at: 1,
                frontend_visible: false,
                payload: BlockPayload::ConversationConfig {
                    harness: cc.as_str().to_owned(),
                    model: slug.to_owned(),
                    reasoning_effort: ReasoningEffort::High,
                },
            }],
            git_dir: None,
            project_dir: None,
            existing_session: None,
            parent_session: None,
            parent_last_block_id: None,
            allowed_harnesses: vec![cc.clone()],
            models: Vec::new(),
        };

        let turn_cfg = resolve_turn_config(&harnesses, &ctx)?;
        assert_eq!(turn_cfg.harness, cc);
        assert_eq!(turn_cfg.model, slug);
        assert_eq!(turn_cfg.effort, ReasoningEffortLevel::High);

        let prior_cfg = resolve_prior_harness_config(&harnesses, &ctx, &cc);
        assert!(matches!(
            prior_cfg,
            Some(ref cfg)
                if cfg.harness == cc
                    && cfg.model == slug
                    && cfg.effort == ReasoningEffortLevel::High
        ));
        Ok(())
    }

    #[test]
    fn subagent_notification_formats_trailing_trigger_prior_transcript_and_interrupt_rules()
    -> Result<(), PromptTestError> {
        use beamshift_core::ledger::{BlockId, BlockPayload, Role, StatusKind};
        use beamshift_core::subagent::{SubagentId, SubagentStatus};

        use super::{
            SessionSeed, TrailingTriggerFocus, build_turn_prompt, extract_trailing_user_prompt,
            first_trailing_user_block_id,
        };

        let blocks = vec![
            make_visible_block(
                1,
                BlockPayload::SubagentNotification {
                    subagent_id: Some(SubagentId::new(4)),
                    role: String::from("researcher"),
                    status: SubagentStatus::Completed,
                    summary: String::from("Initial audit finished."),
                    notified_at: 1_765_827_758_000,
                },
            ),
            make_text_block(2, Role::Assistant, "Reviewed initial audit."),
            make_visible_block(
                3,
                BlockPayload::SubagentNotification {
                    subagent_id: Some(SubagentId::new(5)),
                    role: String::from("reviewer"),
                    status: SubagentStatus::Completed,
                    summary: String::from("Found two edge cases."),
                    notified_at: 1_765_831_358_000,
                },
            ),
        ];

        assert_eq!(first_trailing_user_block_id(&blocks), Some(BlockId::new(3)));
        let trailing =
            extract_trailing_user_prompt(&blocks).ok_or(PromptTestError::MissingTrailingPrompt)?;
        assert_eq!(trailing.focus, TrailingTriggerFocus::SubagentNotification);

        let native = build_turn_prompt(&blocks, &trailing, &SessionSeed::ContinueNative);
        assert_eq!(
            native,
            "[Subagent #5 (reviewer) completed at 2025-12-15T20:42:38Z]\nFound two edge cases.\nCall subagent_get_result with subagent_id=5 to read the full submitted output."
        );

        let prior = build_turn_prompt(&blocks, &trailing, &SessionSeed::PriorTranscript);
        assert!(prior.contains("[Subagent #4 (researcher) completed at 2025-12-15T19:42:38Z]"));
        assert!(prior.contains("Assistant:\nReviewed initial audit."));
        assert!(
            prior.contains("Continue the conversation and handle the latest subagent update:\n\n")
        );

        let failed_blocks = vec![make_visible_block(
            1,
            BlockPayload::SubagentNotification {
                subagent_id: Some(SubagentId::new(9)),
                role: String::from("builder"),
                status: SubagentStatus::Failed,
                summary: String::from("Harness crashed."),
                notified_at: 1_765_831_358_000,
            },
        )];
        let failed_trailing = extract_trailing_user_prompt(&failed_blocks)
            .ok_or(PromptTestError::MissingTrailingPrompt)?;
        let failed_prompt = build_turn_prompt(
            &failed_blocks,
            &failed_trailing,
            &SessionSeed::ContinueNative,
        );
        assert!(failed_prompt.contains("[Subagent #9 (builder) failed at 2025-12-15T20:42:38Z]"));
        assert!(failed_prompt.contains("Harness crashed."));
        assert!(!failed_prompt.contains("subagent_get_result"));

        let interrupted_only = vec![
            make_text_block(1, Role::User, "start"),
            make_visible_block(
                2,
                BlockPayload::Status {
                    kind: StatusKind::Interrupted { detail: None },
                },
            ),
            make_visible_block(
                3,
                BlockPayload::SubagentNotification {
                    subagent_id: Some(SubagentId::new(8)),
                    role: String::from("researcher"),
                    status: SubagentStatus::Completed,
                    summary: String::from("Done"),
                    notified_at: 1_765_831_358_000,
                },
            ),
        ];
        assert!(extract_trailing_user_prompt(&interrupted_only).is_none());
        assert_eq!(first_trailing_user_block_id(&interrupted_only), None);
        Ok(())
    }
}
