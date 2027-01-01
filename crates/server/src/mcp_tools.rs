// SPDX-License-Identifier: AGPL-3.0-only

mod attach_draft;
#[cfg(test)]
mod claim_tests;
mod claims;
mod code_review;
#[cfg(test)]
mod draft_read_tests;
mod draft_render;
#[cfg(test)]
mod draft_render_tests;
mod drafts;
mod fs;
mod get_attachment;
mod git;
mod media;
mod review_git;
#[cfg(test)]
mod review_git_tests;
mod schedule;
pub(crate) mod scope;
mod skills;
#[cfg(test)]
mod snippet_tests;
mod snippets;
pub(crate) mod subagent;
#[cfg(test)]
mod tests;
mod types;
mod workspace_scope;

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt;
use std::io;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

use beamshift_core::access::Permission;
use beamshift_core::board::{
    AuthorKind, AuthorLabelRejection, BoardAuthor, BoardStore, BoardTextRejection, FieldPatch,
    MilestoneId, MilestonePatch, NewMilestone, NewTask, NewTaskRelation, ProjectBoard, Task,
    TaskId, TaskPatch, TaskRelation, TaskRelationId, TaskRelationKind, TaskRelationKindParseError,
    TaskStatus, TaskStatusParseError, TaskTrack, TaskTrackParseError, TaskType, TaskTypeParseError,
    validate_board_description, validate_board_title,
};
use beamshift_core::board_comment::{NewTaskComment, TaskCommentId, TaskCommentRejection};
use beamshift_core::board_draft::{
    BoardDraftRejection, DraftKind, DraftKindParseError, DraftStatus, DraftStatusParseError,
    DraftTarget,
};
use beamshift_core::board_evidence::{
    NewTaskEvidence, TaskEvidenceKind, TaskEvidenceKindParseError, TaskEvidenceRejection,
};
use beamshift_core::board_request::{NewTaskRequest, TaskRequestRejection, TaskRequestStatus};
use beamshift_core::mcp_auth::{McpPermission, McpPrincipal, McpSubject};
use beamshift_core::subagent::MAX_SUBAGENT_DEPTH;
use beamshift_core::task_claim::{
    ClaimIsolationModeParseError, SubjectLiveness, TaskClaimRevocation,
};
use beamshift_core::task_snippet::TaskSnippetRejection;
use beamshift_store::{LedgerError, ScheduleStoreError, SqliteStore, StoreError, TaskWriteRefusal};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use tokio::sync::Notify;
use tokio::task;
use tracing::error;

use crate::board_drafts_api::OpenDraftFileError;
use crate::board_events_api::{
    ChangesQuery, DEFAULT_CHANGES_LIMIT, MAX_CHANGES_LIMIT, query_board_changes_page,
};
use crate::bus::ChangeHub;
#[cfg(test)]
use crate::draft_renderer::ChromiumDraftRenderer;
use crate::draft_renderer::{
    DraftHtmlRenderer, DraftRenderError, DraftRenderLayout, DraftRenderLayoutParseError,
    DraftRenderTheme, DraftRenderThemeParseError,
};
use crate::draft_storage::OpenManagedDraftError;
use crate::subagent_manager::SubagentManager;
#[cfg(test)]
use crate::task_claims::LiveClaimLivenessProbe;
use crate::task_claims::{ClaimPathError, ClaimRuntime};

use media::MAX_MCP_TEXT_BYTES;
use scope::{index_task_scopes, is_draft_authorized_in_snapshot};
use types::{
    AddCommentArgs, AddEvidenceArgs, BoardChangesOutput, ClaimOutput, CommentOutput,
    CreateMilestoneArgs, CreateRequestArgs, CreateTaskArgs, CreateTaskRelationArgs,
    DeleteTaskRelationArgs, EvidenceOutput, GetChangesArgs, GetOverviewArgs, GetTaskArgs,
    MilestoneOutput, MoveTaskStatusArgs, OverviewOutput, OverviewTaskOutput, RelationOutput,
    RequestOutput, SnippetOutput, SubtaskOutput, TaskDetailOutput, TaskMutationOutput,
    UpdateMilestoneArgs, UpdateTaskArgs, schema_add_comment, schema_add_evidence,
    schema_add_snippet, schema_attach_draft, schema_claim_task, schema_create_milestone,
    schema_create_request, schema_create_task, schema_create_task_relation, schema_delete_snippet,
    schema_delete_task_relation, schema_force_unclaim_task, schema_get_attachment,
    schema_get_changes, schema_get_draft, schema_get_overview, schema_get_task, schema_list_drafts,
    schema_move_task_status, schema_release_claim, schema_update_milestone, schema_update_task,
};
pub use types::{CallToolResult, ToolDefinition};

pub struct McpToolContext<'a> {
    pub store: &'a Arc<SqliteStore>,
    pub data_dir: &'a Path,
    pub bus: &'a ChangeHub,
    pub schedule_notify: &'a Notify,
    pub subagents: &'a Arc<SubagentManager>,
    pub claim_runtime: ClaimRuntime,
    pub draft_renderer: Arc<dyn DraftHtmlRenderer>,
}

pub enum ToolInvocation {
    Result(CallToolResult),
    UnknownTool(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BoardTool {
    GetOverview,
    GetChanges,
    GetTask,
    GetAttachment,
    CreateTask,
    UpdateTask,
    MoveTaskStatus,
    AddComment,
    AddEvidence,
    CreateRequest,
    AttachDraft,
    CreateMilestone,
    UpdateMilestone,
    CreateTaskRelation,
    DeleteTaskRelation,
    ScheduleCreate,
    ScheduleList,
    ScheduleUpdate,
    ScheduleCancel,
    ListDrafts,
    GetDraft,
    SubagentListModels,
    SubagentSpawn,
    SubagentSendMessage,
    SubagentStop,
    SubagentList,
    SubagentGetResult,
    SubagentSubmitResult,
    AddSnippet,
    DeleteSnippet,
    ClaimTask,
    ReleaseClaim,
    ForceUnclaimTask,
    SkillLoad,
    CodeReview,
    GitStatus,
    GitDiff,
    GitLog,
    GitShow,
    FsListDir,
    FsGlob,
    FsGrep,
}

struct BoardToolSpec {
    tool: BoardTool,
    name: &'static str,
    description: &'static str,
    reply_only_description: Option<&'static str>,
}

impl BoardTool {
    const SPECS: &[BoardToolSpec] = &[
        BoardToolSpec {
            tool: Self::GetOverview,
            name: "board_get_overview",
            description: "List project milestones and tasks with summary counts and the latest event cursor.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::GetChanges,
            name: "board_get_changes",
            description: "Poll project board changes since a cursor with explicit status (bootstrap, up_to_date, changes_available, filtered_empty).",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::GetTask,
            name: "board_get_task",
            description: "Get full details for one task in this project, including subtasks, relations, snippets, drafts, comments, evidence, and requests.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::GetAttachment,
            name: "board_get_attachment",
            description: "Fetch a board comment attachment by its attachment_id (returns inline image, bounded UTF-8 text, or metadata).",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::CreateTask,
            name: "board_create_task",
            description: "Create a new task on this project board.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::UpdateTask,
            name: "board_update_task",
            description: "Update task fields, status, or track on this project board.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::MoveTaskStatus,
            name: "board_move_task_status",
            description: "Move an authorized task to a permitted status.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::AddComment,
            name: "board_add_comment",
            description: "Post a comment or reply on an authorized task.",
            reply_only_description: Some(
                "Reply to an existing comment thread on an authorized task.",
            ),
        },
        BoardToolSpec {
            tool: Self::AddEvidence,
            name: "board_add_evidence",
            description: "Attach verification evidence (command, file, link, or note) to an authorized task.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::CreateRequest,
            name: "board_create_request",
            description: "Ask a clarifying question or open a request on an authorized task.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::AttachDraft,
            name: "board_attach_draft",
            description: "Attach a visual design draft file from the Project Manager workspace to an authorized task for review. Pass an optional kebab-case slug so newer revisions in the same slot supersede earlier waiting drafts.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::CreateMilestone,
            name: "board_create_milestone",
            description: "Create a new milestone on this project board.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::UpdateMilestone,
            name: "board_update_milestone",
            description: "Update a milestone on this project board.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::CreateTaskRelation,
            name: "board_create_task_relation",
            description: "Link two tasks on this project board with a typed relation.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::DeleteTaskRelation,
            name: "board_delete_task_relation",
            description: "Remove a task relation from this project board.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::ScheduleCreate,
            name: "schedule_create",
            description: "Schedule a one-shot, interval, or cron wake for this Project Manager conversation.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::ScheduleList,
            name: "schedule_list",
            description: "List scheduled wakes owned by this Project Manager conversation.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::ScheduleUpdate,
            name: "schedule_update",
            description: "Update, pause, or resume a scheduled wake owned by this Project Manager conversation.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::ScheduleCancel,
            name: "schedule_cancel",
            description: "Cancel and delete a scheduled wake owned by this Project Manager conversation.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::ListDrafts,
            name: "board_list_drafts",
            description: "List board drafts on tasks and milestones in this project, optionally filtered by task_id, milestone_id, or status.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::GetDraft,
            name: "board_get_draft",
            description: "Read a board draft by its draft_id (HTML design drafts return rendered PNG images with optional layout, theme, and declared state; other drafts return inline image, paginated UTF-8 text, or metadata).",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::SubagentListModels,
            name: "subagent_list_models",
            description: "List available canonical models for spawning subagents.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::SubagentSpawn,
            name: "subagent_spawn",
            description: "Spawn an asynchronous subagent with an optional model override, workspace subdirectory, and permission attenuation.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::SubagentSendMessage,
            name: "subagent_send_message",
            description: "Send a follow-up steering message to one of your currently running subagents.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::SubagentStop,
            name: "subagent_stop",
            description: "Permanently stop one of your currently running subagents and any nested children.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::SubagentList,
            name: "subagent_list",
            description: "List subagents spawned by your conversation or subagent session.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::SubagentGetResult,
            name: "subagent_get_result",
            description: "Read the stored deliverable submitted by a completed subagent with UTF-8 byte pagination.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::SubagentSubmitResult,
            name: "subagent_submit_result",
            description: "Submit your final summary and complete content to your parent and permanently close this subagent session.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::AddSnippet,
            name: "board_add_snippet",
            description: "Attach a verbatim quote or snippet to an authorized task on this project board.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::DeleteSnippet,
            name: "board_delete_snippet",
            description: "Remove a quote or snippet from an authorized task on this project board.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::ClaimTask,
            name: "board_claim_task",
            description: "Atomically claim a manual-track task (defaults to `worktree` on Git-backed projects using the session worktree when `path` is omitted; `in_tree` is explicit opt-in, or `read_only` for inspection).",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::ReleaseClaim,
            name: "board_release_claim",
            description: "Release your active claim on a manual-track task, optionally returning it to ready.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::ForceUnclaimTask,
            name: "board_force_unclaim_task",
            description: "Force-release a manual-track task claim if and only if the holding session is no longer running.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::SkillLoad,
            name: "skill_load",
            description: "Load an optional on-demand built-in Beamshift skill by ID.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::CodeReview,
            name: "code_review",
            description: "Launch parallel, read-only, lens-focused adversarial code review subagents against the current workspace diff.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::GitStatus,
            name: "git_status",
            description: "Inspect read-only Git working tree status scoped to your confined workspace.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::GitDiff,
            name: "git_diff",
            description: "Inspect read-only Git diffs (unstaged, staged, or against a base_ref/range) scoped to your confined workspace.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::GitLog,
            name: "git_log",
            description: "Inspect read-only Git commit history scoped to your confined workspace.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::GitShow,
            name: "git_show",
            description: "Inspect a single Git commit diff or a confined file's contents at a revision read-only.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::FsListDir,
            name: "fs_list_dir",
            description: "List directory entries inside your confined workspace read-only without following symlinks.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::FsGlob,
            name: "fs_glob",
            description: "Find regular files matching a glob pattern inside your confined workspace read-only without following symlinks.",
            reply_only_description: None,
        },
        BoardToolSpec {
            tool: Self::FsGrep,
            name: "fs_grep",
            description: "Search UTF-8 regular files for a literal or regex pattern inside your confined workspace read-only without following symlinks.",
            reply_only_description: None,
        },
    ];

    fn spec(self) -> &'static BoardToolSpec {
        match self {
            Self::GetOverview => &Self::SPECS[0],
            Self::GetChanges => &Self::SPECS[1],
            Self::GetTask => &Self::SPECS[2],
            Self::GetAttachment => &Self::SPECS[3],
            Self::CreateTask => &Self::SPECS[4],
            Self::UpdateTask => &Self::SPECS[5],
            Self::MoveTaskStatus => &Self::SPECS[6],
            Self::AddComment => &Self::SPECS[7],
            Self::AddEvidence => &Self::SPECS[8],
            Self::CreateRequest => &Self::SPECS[9],
            Self::AttachDraft => &Self::SPECS[10],
            Self::CreateMilestone => &Self::SPECS[11],
            Self::UpdateMilestone => &Self::SPECS[12],
            Self::CreateTaskRelation => &Self::SPECS[13],
            Self::DeleteTaskRelation => &Self::SPECS[14],
            Self::ScheduleCreate => &Self::SPECS[15],
            Self::ScheduleList => &Self::SPECS[16],
            Self::ScheduleUpdate => &Self::SPECS[17],
            Self::ScheduleCancel => &Self::SPECS[18],
            Self::ListDrafts => &Self::SPECS[19],
            Self::GetDraft => &Self::SPECS[20],
            Self::SubagentListModels => &Self::SPECS[21],
            Self::SubagentSpawn => &Self::SPECS[22],
            Self::SubagentSendMessage => &Self::SPECS[23],
            Self::SubagentStop => &Self::SPECS[24],
            Self::SubagentList => &Self::SPECS[25],
            Self::SubagentGetResult => &Self::SPECS[26],
            Self::SubagentSubmitResult => &Self::SPECS[27],
            Self::AddSnippet => &Self::SPECS[28],
            Self::DeleteSnippet => &Self::SPECS[29],
            Self::ClaimTask => &Self::SPECS[30],
            Self::ReleaseClaim => &Self::SPECS[31],
            Self::ForceUnclaimTask => &Self::SPECS[32],
            Self::SkillLoad => &Self::SPECS[33],
            Self::CodeReview => &Self::SPECS[34],
            Self::GitStatus => &Self::SPECS[35],
            Self::GitDiff => &Self::SPECS[36],
            Self::GitLog => &Self::SPECS[37],
            Self::GitShow => &Self::SPECS[38],
            Self::FsListDir => &Self::SPECS[39],
            Self::FsGlob => &Self::SPECS[40],
            Self::FsGrep => &Self::SPECS[41],
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        self.spec().name
    }

    fn is_visible_to(self, principal: &McpPrincipal) -> bool {
        match self {
            Self::GetOverview => {
                principal.has_permission(McpPermission::BoardTasksRead)
                    && principal.has_permission(McpPermission::BoardMilestonesRead)
            }
            Self::GetChanges | Self::GetTask => {
                principal.has_permission(McpPermission::BoardTasksRead)
            }
            Self::GetAttachment => {
                principal.has_permission(McpPermission::BoardTasksRead)
                    && principal.has_permission(McpPermission::BoardCommentsRead)
            }
            Self::ListDrafts | Self::GetDraft => {
                principal.has_permission(McpPermission::BoardDraftsRead)
            }
            Self::CreateTask => principal.has_permission(McpPermission::BoardTasksCreate),
            Self::UpdateTask => {
                principal.has_permission(McpPermission::BoardTasksEditFields)
                    || principal.has_permission(McpPermission::BoardTasksSetTrack)
            }
            Self::MoveTaskStatus => principal.has_permission(McpPermission::BoardTasksMoveStatus),
            Self::AddComment => {
                principal.has_permission(McpPermission::BoardCommentsCreate)
                    || principal.has_permission(McpPermission::BoardCommentsReply)
            }
            Self::AddEvidence => principal.has_permission(McpPermission::BoardEvidenceWrite),
            Self::CreateRequest => principal.has_permission(McpPermission::BoardRequestsCreate),
            Self::AttachDraft => {
                principal.has_permission(McpPermission::BoardDraftsWrite)
                    && matches!(principal.sub, McpSubject::ManagerConversation(_))
            }
            Self::CreateMilestone | Self::UpdateMilestone => {
                principal.has_permission(McpPermission::BoardMilestonesWrite)
            }
            Self::CreateTaskRelation | Self::DeleteTaskRelation => {
                principal.has_permission(McpPermission::BoardTasksEditFields)
            }
            Self::ScheduleCreate
            | Self::ScheduleList
            | Self::ScheduleUpdate
            | Self::ScheduleCancel => {
                principal.has_permission(McpPermission::SchedulesManageOwn)
                    && matches!(principal.sub, McpSubject::ManagerConversation(_))
            }
            Self::SubagentListModels
            | Self::SubagentSendMessage
            | Self::SubagentStop
            | Self::SubagentList
            | Self::SubagentGetResult => {
                principal.has_permission(McpPermission::SubagentsManage)
                    && principal.sub.can_manage_subagents()
            }
            Self::SubagentSpawn => {
                principal.has_permission(McpPermission::SubagentsManage)
                    && principal.subagent_depth < MAX_SUBAGENT_DEPTH
                    && principal.sub.can_manage_subagents()
            }
            Self::CodeReview => {
                principal.has_permission(McpPermission::SubagentsManage)
                    && principal.has_permission(McpPermission::GitRead)
                    && principal.subagent_depth < MAX_SUBAGENT_DEPTH
                    && principal.sub.can_manage_subagents()
            }
            Self::SubagentSubmitResult => {
                principal.has_permission(McpPermission::SubagentSubmitResult)
                    && matches!(principal.sub, McpSubject::Subagent(_))
            }
            Self::AddSnippet | Self::DeleteSnippet => {
                principal.has_permission(McpPermission::BoardSnippetsWrite)
            }
            Self::ClaimTask | Self::ReleaseClaim | Self::ForceUnclaimTask => {
                principal.has_permission(McpPermission::BoardTasksClaim)
                    && principal.allows_track(TaskTrack::Manual)
            }
            Self::SkillLoad => skills::can_load_skills(principal),
            Self::GitStatus | Self::GitDiff | Self::GitLog | Self::GitShow => {
                principal.has_permission(McpPermission::GitRead)
            }
            Self::FsListDir | Self::FsGlob | Self::FsGrep => {
                principal.has_permission(McpPermission::FilesRead)
            }
        }
    }

    fn definition(self, principal: &McpPrincipal) -> ToolDefinition {
        let spec = self.spec();
        let reply_only = !principal.has_permission(McpPermission::BoardCommentsCreate);
        let description = match self {
            Self::MoveTaskStatus
                if principal.allows_status_transition(TaskStatus::Ready, TaskStatus::Recorded)
                    || principal
                        .allows_status_transition(TaskStatus::InProgress, TaskStatus::Recorded) =>
            {
                Cow::Owned(format!(
                    "{} Top-level `ready` or `in_progress` tasks may be shelved back to `recorded`; promoting `recorded` tasks and marking top-level tasks `done` remain user-only.",
                    spec.description
                ))
            }
            _ if reply_only => {
                Cow::Borrowed(spec.reply_only_description.unwrap_or(spec.description))
            }
            _ => Cow::Borrowed(spec.description),
        };
        let input_schema = match self {
            Self::GetOverview => schema_get_overview(),
            Self::GetChanges => schema_get_changes(),
            Self::GetTask => schema_get_task(),
            Self::GetAttachment => schema_get_attachment(),
            Self::ListDrafts => schema_list_drafts(),
            Self::GetDraft => schema_get_draft(),
            Self::CreateTask => schema_create_task(principal),
            Self::UpdateTask => schema_update_task(principal),
            Self::MoveTaskStatus => schema_move_task_status(principal),
            Self::AddComment => schema_add_comment(reply_only),
            Self::AddEvidence => schema_add_evidence(),
            Self::CreateRequest => schema_create_request(),
            Self::AttachDraft => schema_attach_draft(),
            Self::CreateMilestone => schema_create_milestone(),
            Self::UpdateMilestone => schema_update_milestone(),
            Self::CreateTaskRelation => schema_create_task_relation(),
            Self::DeleteTaskRelation => schema_delete_task_relation(),
            Self::ScheduleCreate => schedule::schema_schedule_create(),
            Self::ScheduleList => schedule::schema_schedule_list(),
            Self::ScheduleUpdate => schedule::schema_schedule_update(),
            Self::ScheduleCancel => schedule::schema_schedule_cancel(),
            Self::SubagentListModels => subagent::schema_subagent_list_models(),
            Self::SubagentSpawn => subagent::schema_subagent_spawn(),
            Self::SubagentSendMessage => subagent::schema_subagent_send_message(),
            Self::SubagentStop => subagent::schema_subagent_stop(),
            Self::SubagentList => subagent::schema_subagent_list(),
            Self::SubagentGetResult => subagent::schema_subagent_get_result(),
            Self::SubagentSubmitResult => subagent::schema_subagent_submit_result(),
            Self::AddSnippet => schema_add_snippet(),
            Self::DeleteSnippet => schema_delete_snippet(),
            Self::ClaimTask => schema_claim_task(),
            Self::ReleaseClaim => schema_release_claim(),
            Self::ForceUnclaimTask => schema_force_unclaim_task(),
            Self::SkillLoad => skills::schema_skill_load(principal),
            Self::CodeReview => code_review::schema_code_review(),
            Self::GitStatus => git::schema_git_status(),
            Self::GitDiff => git::schema_git_diff(),
            Self::GitLog => git::schema_git_log(),
            Self::GitShow => git::schema_git_show(),
            Self::FsListDir => fs::schema_fs_list_dir(),
            Self::FsGlob => fs::schema_fs_glob(),
            Self::FsGrep => fs::schema_fs_grep(),
        };
        ToolDefinition {
            name: spec.name,
            description,
            input_schema,
        }
    }
}

impl FromStr for BoardTool {
    type Err = ();

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::SPECS
            .iter()
            .find(|spec| spec.name == raw)
            .map(|spec| spec.tool)
            .ok_or(())
    }
}

#[derive(Debug)]
enum ToolCallError {
    ToolNotAllowed(BoardTool),
    MissingPermission(McpPermission),
    InvalidArgs(serde_json::Error),
    InvalidStatus(TaskStatusParseError),
    InvalidTrack(TaskTrackParseError),
    InvalidTaskType(TaskTypeParseError),
    InvalidEvidenceKind(TaskEvidenceKindParseError),
    InvalidDraftKind(DraftKindParseError),
    InvalidDraftStatus(DraftStatusParseError),
    InvalidDraftLayout(DraftRenderLayoutParseError),
    InvalidDraftTheme(DraftRenderThemeParseError),
    InvalidRelationKind(TaskRelationKindParseError),
    InvalidClaimIsolationMode(ClaimIsolationModeParseError),
    ClaimPath(Box<ClaimPathError>),
    ClaimRevoked(Box<TaskClaimRevocation>),
    TaskNotClaimed(i64),
    TaskClaimedByAnotherSession {
        task_id: i64,
        claimed_task_id: i64,
        owner_label: String,
        liveness: SubjectLiveness,
    },
    ConflictingDraftTargetFilters,
    InvalidDraftMaxBytes,
    HtmlDraftPaginationNotAllowed,
    RenderOptionsCombinedWithPagination,
    RenderOptionsRequireHtmlDraft,
    RenderedDraftImageOversized {
        layout: &'static str,
        size_bytes: u64,
    },
    DraftRender(DraftRenderError),
    DraftOffsetOutOfRange {
        offset_bytes: u64,
        size_bytes: u64,
    },
    DraftOffsetNotCharBoundary {
        offset_bytes: u64,
    },
    DraftMaxBytesTooSmall {
        max_bytes: usize,
        offset_bytes: u64,
    },
    Title(BoardTextRejection),
    Description(BoardTextRejection),
    Author(AuthorLabelRejection),
    Comment(TaskCommentRejection),
    Evidence(TaskEvidenceRejection),
    Request(TaskRequestRejection),
    Snippet(TaskSnippetRejection),
    Draft(BoardDraftRejection),
    DraftFile(attach_draft::DraftFileError),
    OpenDraftFile(OpenDraftFileError),
    DraftReadIo(io::Error),
    DraftRequiresManagerSession,
    SkillLoadUnavailable,
    InvalidSkillId(String),
    Schedule(schedule::ScheduleToolError),
    Subagent(subagent::SubagentToolError),
    CodeReview(crate::code_review::CodeReviewError),
    Git(git::GitToolError),
    Fs(fs::FsToolError),
    ReviewGit(review_git::ReviewGitError),
    NoFieldsToUpdate,
    ReplyRequiresParentComment,
    TrackNotAllowedForCreate(TaskTrack),
    CreateStatusNotAllowed(TaskStatus),
    TargetStatusNotAllowed(TaskStatus),
    TaskNotFound,
    MilestoneNotFound,
    DraftNotFound,
    AttachmentNotFound,
    AttachmentIo(io::Error),
    RelationNotFound,
    SnippetNotFound,
    Store(StoreError),
    StorageJoin(task::JoinError),
    SerializeOutput(serde_json::Error),
    SerializeInvocationArgs(serde_json::Error),
}

impl ToolCallError {
    fn into_tool_result(self) -> CallToolResult {
        match &self {
            Self::StorageJoin(err) => {
                error!(%err, "MCP board storage task ended abnormally");
            }
            Self::SerializeOutput(err) => {
                error!(%err, "failed to serialize MCP tool output");
            }
            Self::SerializeInvocationArgs(err) => {
                error!(%err, "failed to serialize MCP tool invocation arguments");
            }
            Self::DraftFile(attach_draft::DraftFileError::ReadIo(err)) => {
                error!(%err, "failed to read draft source file");
            }
            Self::DraftFile(attach_draft::DraftFileError::WriteIo(err)) => {
                error!(%err, "failed to write managed draft file");
            }
            Self::OpenDraftFile(OpenDraftFileError::LoadProject { project_id, source }) => {
                error!(
                    %source,
                    project_id = project_id.as_str(),
                    "failed to load project while opening board draft file"
                );
            }
            Self::OpenDraftFile(
                err @ (OpenDraftFileError::LoadDraft(_)
                | OpenDraftFileError::Io(_)
                | OpenDraftFileError::Managed(OpenManagedDraftError::Io(_))),
            ) => {
                error!(%err, "failed to open board draft file");
            }
            Self::DraftReadIo(err) => {
                error!(%err, "failed to read board draft file");
            }
            Self::DraftRender(err)
                if !matches!(
                    err,
                    DraftRenderError::UnknownState { .. } | DraftRenderError::BlankState
                ) =>
            {
                error!(%err, "failed to render HTML board draft");
            }
            Self::AttachmentIo(err) => {
                error!(%err, "failed to read board comment attachment");
            }
            Self::ReviewGit(err @ review_git::ReviewGitError::GitInspect { .. }) => {
                error!(%err, "failed to inspect Git checkout before moving task to in_review");
            }
            Self::Store(err) if is_unexpected_store_error(err) => {
                error!(
                    error = %err,
                    cause = err.source().map(tracing::field::display),
                    "MCP board storage operation failed"
                );
            }
            _ => {}
        }
        CallToolResult::error(self.to_string())
    }
}

fn is_unexpected_store_error(err: &StoreError) -> bool {
    !matches!(
        err,
        StoreError::ProjectNotFound { .. }
            | StoreError::MilestoneNotFound { .. }
            | StoreError::TaskNotFound { .. }
            | StoreError::DraftSuperseded { .. }
            | StoreError::TaskWriteRefused(_)
            | StoreError::TaskClaimConflict(_)
            | StoreError::TaskClaimRevoked(_)
            | StoreError::TaskClaimNotOwned { .. }
            | StoreError::BoardLink(_)
            | StoreError::BoardTransition(_)
            | StoreError::ParentTaskNotFound { .. }
            | StoreError::ParentCommentNotFound { .. }
            | StoreError::CannotNestSelf { .. }
            | StoreError::CannotNestUnderSubtask { .. }
            | StoreError::CannotNestTaskWithChildren { .. }
            | StoreError::Ledger(LedgerError::ConversationNotFound { .. })
            | StoreError::Schedule(
                ScheduleStoreError::Validation(_) | ScheduleStoreError::ActiveLimitReached { .. }
            )
    )
}

impl fmt::Display for ToolCallError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ToolNotAllowed(tool) => write!(
                formatter,
                "Permission denied: tool '{}' is not available for your session.",
                tool.as_str()
            ),
            Self::MissingPermission(permission) => {
                write!(formatter, "Permission denied: missing '{permission}'.")
            }
            Self::InvalidArgs(err) => write!(formatter, "Invalid tool arguments: {err}"),
            Self::InvalidStatus(err) => write!(
                formatter,
                "{err}. Status must be one of: recorded, ready, in_progress, in_review, done."
            ),
            Self::InvalidTrack(err) => write!(
                formatter,
                "{err}. Track must be one of: manual, orchestrated."
            ),
            Self::InvalidTaskType(err) => format_allowed_values(
                formatter,
                err,
                "Task type",
                TaskType::ALL.iter().map(|kind| kind.as_str()),
            ),
            Self::InvalidEvidenceKind(err) => write!(
                formatter,
                "{err}. Evidence kind must be one of: command, file, link, note."
            ),
            Self::InvalidRelationKind(err) => format_allowed_values(
                formatter,
                err,
                "Relation kind",
                TaskRelationKind::ALL.iter().map(|kind| kind.as_str()),
            ),
            Self::InvalidClaimIsolationMode(_)
            | Self::ClaimPath(_)
            | Self::ClaimRevoked(_)
            | Self::TaskNotClaimed(_)
            | Self::TaskClaimedByAnotherSession { .. } => self.format_claim_error(formatter),
            Self::InvalidDraftKind(_)
            | Self::InvalidDraftStatus(_)
            | Self::InvalidDraftLayout(_)
            | Self::InvalidDraftTheme(_)
            | Self::DraftRender(_)
            | Self::ConflictingDraftTargetFilters
            | Self::InvalidDraftMaxBytes
            | Self::HtmlDraftPaginationNotAllowed
            | Self::RenderOptionsCombinedWithPagination
            | Self::RenderOptionsRequireHtmlDraft
            | Self::RenderedDraftImageOversized { .. }
            | Self::DraftOffsetOutOfRange { .. }
            | Self::DraftOffsetNotCharBoundary { .. }
            | Self::DraftMaxBytesTooSmall { .. } => self.format_draft_arg_error(formatter),
            Self::Title(rejection) => format_text_rejection(formatter, "Title", *rejection),
            Self::Description(rejection) => {
                format_text_rejection(formatter, "Description", *rejection)
            }
            Self::Author(err) => err.fmt(formatter),
            Self::Comment(err) => err.fmt(formatter),
            Self::Evidence(err) => err.fmt(formatter),
            Self::Request(err) => err.fmt(formatter),
            Self::Snippet(err) => err.fmt(formatter),
            Self::Draft(err) => err.fmt(formatter),
            Self::DraftFile(err) => err.fmt(formatter),
            Self::OpenDraftFile(err) => err.fmt(formatter),
            Self::DraftReadIo(_) => formatter.write_str("Failed to read draft file."),
            Self::Schedule(err) => err.fmt(formatter),
            Self::Subagent(err) => err.fmt(formatter),
            Self::CodeReview(err) => err.fmt(formatter),
            Self::Git(err) => err.fmt(formatter),
            Self::Fs(err) => err.fmt(formatter),
            Self::ReviewGit(err) => err.fmt(formatter),
            Self::DraftRequiresManagerSession
            | Self::SkillLoadUnavailable
            | Self::InvalidSkillId(_)
            | Self::NoFieldsToUpdate
            | Self::ReplyRequiresParentComment
            | Self::TrackNotAllowedForCreate(_)
            | Self::CreateStatusNotAllowed(_)
            | Self::TargetStatusNotAllowed(_)
            | Self::TaskNotFound
            | Self::MilestoneNotFound
            | Self::DraftNotFound
            | Self::AttachmentNotFound
            | Self::AttachmentIo(_)
            | Self::RelationNotFound
            | Self::SnippetNotFound
            | Self::Store(_)
            | Self::StorageJoin(_)
            | Self::SerializeOutput(_)
            | Self::SerializeInvocationArgs(_) => self.format_policy_or_store_error(formatter),
        }
    }
}

impl ToolCallError {
    fn format_policy_or_store_error(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DraftRequiresManagerSession => formatter.write_str(
                "Permission denied: draft attachment is only available in Project Manager sessions.",
            ),
            Self::SkillLoadUnavailable => formatter.write_str(
                "Permission denied: this session has no optional on-demand skills available.",
            ),
            Self::InvalidSkillId(raw) => write!(
                formatter,
                "Unknown or disallowed on-demand skill_id '{raw}'."
            ),
            Self::NoFieldsToUpdate => formatter.write_str("No fields specified to update."),
            Self::ReplyRequiresParentComment => formatter.write_str(
                "Your session may only reply to existing comments (provide parent_comment_id).",
            ),
            Self::TrackNotAllowedForCreate(track) => write!(
                formatter,
                "Your session is not allowed to create tasks on the '{track}' track."
            ),
            Self::CreateStatusNotAllowed(status) => write!(
                formatter,
                "Your session is not allowed to create tasks in status '{status}'."
            ),
            Self::TargetStatusNotAllowed(status) => write!(
                formatter,
                "Your session is not allowed to move tasks to status '{status}'."
            ),
            Self::TaskNotFound => formatter.write_str("Task not found."),
            Self::MilestoneNotFound => formatter.write_str("Milestone not found."),
            Self::DraftNotFound => formatter.write_str("Draft not found."),
            Self::AttachmentNotFound => formatter.write_str("Attachment not found."),
            Self::AttachmentIo(_) => formatter.write_str("Failed to read comment attachment."),
            Self::RelationNotFound => formatter.write_str("Task relation not found."),
            Self::SnippetNotFound => formatter.write_str("Snippet not found."),
            Self::Store(err) => format_store_error(err, formatter),
            Self::StorageJoin(_) => formatter.write_str("Storage task failed."),
            Self::SerializeOutput(_) => formatter.write_str("Failed to format tool output."),
            Self::SerializeInvocationArgs(_) => {
                formatter.write_str("Failed to serialize tool invocation arguments.")
            }
            _ => Ok(()),
        }
    }
    fn format_claim_error(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidClaimIsolationMode(err) => format_allowed_values(
                formatter,
                err,
                "Isolation mode",
                beamshift_core::task_claim::ClaimIsolationMode::ALL
                    .iter()
                    .map(|mode| mode.as_str()),
            ),
            Self::ClaimPath(err) => fmt::Display::fmt(err, formatter),
            Self::ClaimRevoked(rev) => {
                formatter.write_str(&claims::format_revocation_stop_message(rev))
            }
            Self::TaskNotClaimed(id) => {
                write!(formatter, "Task #{id} does not have an active claim.")
            }
            Self::TaskClaimedByAnotherSession {
                task_id,
                claimed_task_id,
                owner_label,
                liveness,
            } => {
                let state_note = match liveness {
                    SubjectLiveness::Alive => "still running",
                    SubjectLiveness::Unknown => "liveness could not be verified",
                    SubjectLiveness::Dead => "stopped",
                };
                if task_id == claimed_task_id {
                    write!(
                        formatter,
                        "Cannot modify task #{task_id}: it is actively claimed by {owner_label} ({state_note}). Coordinate with that session or wait until it stops or releases the claim."
                    )
                } else {
                    write!(
                        formatter,
                        "Cannot modify task #{task_id}: sub-task #{claimed_task_id} is actively claimed by {owner_label} ({state_note}). Coordinate with that session or wait until it stops or releases the claim."
                    )
                }
            }
            _ => Ok(()),
        }
    }

    fn format_draft_arg_error(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDraftKind(err) => format_allowed_values(
                formatter,
                err,
                "Draft kind",
                DraftKind::ALL.iter().map(|kind| kind.as_str()),
            ),
            Self::InvalidDraftStatus(err) => format_allowed_values(
                formatter,
                err,
                "Draft status",
                DraftStatus::ALL.iter().map(|status| status.as_str()),
            ),
            Self::InvalidDraftLayout(err) => format_allowed_values(
                formatter,
                err,
                "Layout",
                DraftRenderLayout::ALL.iter().map(|layout| layout.as_str()),
            ),
            Self::InvalidDraftTheme(err) => format_allowed_values(
                formatter,
                err,
                "Theme",
                DraftRenderTheme::ALL.iter().map(|theme| theme.as_str()),
            ),
            Self::DraftRender(err) => fmt::Display::fmt(err, formatter),
            Self::ConflictingDraftTargetFilters => {
                formatter.write_str("Specify either task_id or milestone_id, not both.")
            }
            Self::InvalidDraftMaxBytes => write!(
                formatter,
                "Invalid tool arguments: max_bytes must be between 1 and {MAX_MCP_TEXT_BYTES}."
            ),
            Self::HtmlDraftPaginationNotAllowed => formatter.write_str(
                "Invalid tool arguments: offset_bytes and max_bytes are not allowed for HTML drafts. HTML design drafts are returned as rendered PNG images; pass optional layout (desktop, mobile), theme (dark, light), or state instead.",
            ),
            Self::RenderOptionsCombinedWithPagination => formatter.write_str(
                "Invalid tool arguments: offset_bytes and max_bytes cannot be combined with layout, theme, or state render options.",
            ),
            Self::RenderOptionsRequireHtmlDraft => formatter.write_str(
                "Invalid tool arguments: layout, theme, and state are only supported for HTML drafts.",
            ),
            Self::RenderedDraftImageOversized { layout, size_bytes } => write!(
                formatter,
                "Rendered PNG for layout '{layout}' ({size_bytes} bytes) exceeds the inline image limit."
            ),
            Self::DraftOffsetOutOfRange {
                offset_bytes,
                size_bytes,
            } => write!(
                formatter,
                "Invalid tool arguments: offset_bytes ({offset_bytes}) exceeds draft size ({size_bytes} bytes)."
            ),
            Self::DraftOffsetNotCharBoundary { offset_bytes } => write!(
                formatter,
                "Invalid tool arguments: offset_bytes ({offset_bytes}) is not on a UTF-8 character boundary; use next_offset_bytes from a prior page."
            ),
            Self::DraftMaxBytesTooSmall {
                max_bytes,
                offset_bytes,
            } => write!(
                formatter,
                "Invalid tool arguments: max_bytes ({max_bytes}) is too small to fit the next UTF-8 character at offset_bytes ({offset_bytes})."
            ),
            _ => Ok(()),
        }
    }
}

fn format_allowed_values<'a>(
    formatter: &mut fmt::Formatter<'_>,
    err: &impl fmt::Display,
    label: &str,
    values: impl Iterator<Item = &'a str>,
) -> fmt::Result {
    let allowed: Vec<&str> = values.collect();
    match allowed.as_slice() {
        [only] => write!(formatter, "{err}. {label} must be {only}."),
        _ => write!(
            formatter,
            "{err}. {label} must be one of: {}.",
            allowed.join(", ")
        ),
    }
}

fn format_text_rejection(
    formatter: &mut fmt::Formatter<'_>,
    label: &str,
    rejection: BoardTextRejection,
) -> fmt::Result {
    match rejection {
        BoardTextRejection::Empty => write!(formatter, "{label} cannot be empty."),
        BoardTextRejection::TooLong { max_chars } => {
            write!(formatter, "{label} must be at most {max_chars} characters.")
        }
    }
}

impl Error for ToolCallError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidArgs(err)
            | Self::SerializeOutput(err)
            | Self::SerializeInvocationArgs(err) => Some(err),
            Self::InvalidStatus(err) => Some(err),
            Self::InvalidTrack(err) => Some(err),
            Self::InvalidTaskType(err) => Some(err),
            Self::InvalidEvidenceKind(err) => Some(err),
            Self::InvalidDraftKind(err) => Some(err),
            Self::InvalidDraftStatus(err) => Some(err),
            Self::InvalidDraftLayout(err) => Some(err),
            Self::InvalidDraftTheme(err) => Some(err),
            Self::InvalidRelationKind(err) => Some(err),
            Self::InvalidClaimIsolationMode(err) => Some(err),
            Self::ClaimPath(err) => Some(err.as_ref()),
            Self::Author(err) => Some(err),
            Self::Comment(err) => Some(err),
            Self::Evidence(err) => Some(err),
            Self::Request(err) => Some(err),
            Self::Snippet(err) => Some(err),
            Self::Draft(err) => Some(err),
            Self::DraftFile(err) => Some(err),
            Self::OpenDraftFile(err) => Some(err),
            Self::DraftReadIo(err) | Self::AttachmentIo(err) => Some(err),
            Self::DraftRender(err) => Some(err),
            Self::Schedule(err) => Some(err),
            Self::Subagent(err) => Some(err),
            Self::CodeReview(err) => Some(err),
            Self::Git(err) => Some(err),
            Self::Fs(err) => Some(err),
            Self::ReviewGit(err) => Some(err),
            Self::Store(err) => Some(err),
            Self::StorageJoin(err) => Some(err),
            Self::ToolNotAllowed(_)
            | Self::MissingPermission(_)
            | Self::ConflictingDraftTargetFilters
            | Self::InvalidDraftMaxBytes
            | Self::HtmlDraftPaginationNotAllowed
            | Self::RenderOptionsCombinedWithPagination
            | Self::RenderOptionsRequireHtmlDraft
            | Self::RenderedDraftImageOversized { .. }
            | Self::DraftOffsetOutOfRange { .. }
            | Self::DraftOffsetNotCharBoundary { .. }
            | Self::DraftMaxBytesTooSmall { .. }
            | Self::Title(_)
            | Self::Description(_)
            | Self::DraftRequiresManagerSession
            | Self::SkillLoadUnavailable
            | Self::InvalidSkillId(_)
            | Self::NoFieldsToUpdate
            | Self::ReplyRequiresParentComment
            | Self::TrackNotAllowedForCreate(_)
            | Self::CreateStatusNotAllowed(_)
            | Self::TargetStatusNotAllowed(_)
            | Self::TaskNotFound
            | Self::MilestoneNotFound
            | Self::DraftNotFound
            | Self::AttachmentNotFound
            | Self::RelationNotFound
            | Self::SnippetNotFound
            | Self::ClaimRevoked(_)
            | Self::TaskNotClaimed(_)
            | Self::TaskClaimedByAnotherSession { .. } => None,
        }
    }
}

fn format_store_error(err: &StoreError, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    match err {
        StoreError::ProjectNotFound { .. } => formatter.write_str("Project not found."),
        StoreError::MilestoneNotFound { .. } => formatter.write_str("Milestone not found."),
        StoreError::TaskNotFound { .. } => formatter.write_str("Task not found."),
        StoreError::TaskWriteRefused(TaskWriteRefusal::CreateTrackNotAllowed { track }) => write!(
            formatter,
            "Your session is not allowed to create tasks on the '{track}' track."
        ),
        StoreError::TaskWriteRefused(TaskWriteRefusal::TrackNotAllowed { id, track }) => write!(
            formatter,
            "Your session is not allowed to modify task #{id} on the '{track}' track."
        ),
        StoreError::TaskWriteRefused(TaskWriteRefusal::TrackChangeNotAllowed { id, from, to }) => {
            write!(
                formatter,
                "Your session is not allowed to change task #{id} from the '{from}' track to the '{to}' track."
            )
        }
        StoreError::TaskWriteRefused(TaskWriteRefusal::StatusNotAllowed { id, status }) => write!(
            formatter,
            "Your session is not allowed to modify task #{id} while its status is '{status}'."
        ),
        StoreError::TaskWriteRefused(TaskWriteRefusal::StatusTransitionNotAllowed {
            id,
            from,
            to,
        }) => write!(
            formatter,
            "Your session is not allowed to move task #{id} from '{from}' to '{to}'."
        ),
        StoreError::TaskClaimConflict(conflict) => fmt::Display::fmt(conflict, formatter),
        StoreError::TaskClaimRevoked(rev) => {
            formatter.write_str(&claims::format_revocation_stop_message(rev))
        }
        StoreError::TaskClaimNotOwned {
            task_id,
            owner_label,
        } => write!(
            formatter,
            "Task #{task_id} is currently claimed by {owner_label}, not by your session."
        ),
        StoreError::ParentTaskNotFound { .. } => formatter.write_str("Parent task not found."),
        StoreError::ParentCommentNotFound { .. } => {
            formatter.write_str("Parent comment not found on this task.")
        }
        StoreError::CannotNestSelf { .. } => {
            formatter.write_str("A task cannot be nested under itself.")
        }
        StoreError::CannotNestUnderSubtask { .. } => {
            formatter.write_str("A task cannot be nested under a sub-task.")
        }
        StoreError::CannotNestTaskWithChildren { .. } => {
            formatter.write_str("A task with sub-tasks cannot be nested.")
        }
        StoreError::BoardLink(err) => fmt::Display::fmt(err, formatter),
        StoreError::BoardTransition(refusal) => fmt::Display::fmt(refusal, formatter),
        StoreError::Ledger(LedgerError::ConversationNotFound { .. }) => {
            formatter.write_str("Conversation not found.")
        }
        StoreError::Schedule(
            err @ (ScheduleStoreError::Validation(_)
            | ScheduleStoreError::ActiveLimitReached { .. }),
        ) => fmt::Display::fmt(err, formatter),
        _ => formatter.write_str("Board storage operation failed."),
    }
}

#[must_use]
pub fn list_tools(principal: &McpPrincipal) -> Vec<ToolDefinition> {
    BoardTool::SPECS
        .iter()
        .map(|spec| spec.tool)
        .filter(|tool| tool.is_visible_to(principal))
        .map(|tool| tool.definition(principal))
        .collect()
}

pub async fn call_tool(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
    name: &str,
    arguments: Option<Value>,
) -> ToolInvocation {
    let Ok(tool) = name.parse::<BoardTool>() else {
        return ToolInvocation::UnknownTool(name.to_owned());
    };
    if !tool.is_visible_to(principal) {
        return ToolInvocation::Result(ToolCallError::ToolNotAllowed(tool).into_tool_result());
    }
    let outcome = dispatch_board_tool(ctx, principal, tool, arguments).await;
    ToolInvocation::Result(match outcome {
        Ok(result) => result,
        Err(err) => err.into_tool_result(),
    })
}

async fn dispatch_board_tool(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
    tool: BoardTool,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    match tool {
        BoardTool::GetOverview => {
            handle_get_overview_with_liveness(&ctx.claim_runtime, principal, arguments).await
        }
        BoardTool::GetChanges => handle_get_changes(ctx.store, principal, arguments).await,
        BoardTool::GetTask => {
            handle_get_task_with_liveness(&ctx.claim_runtime, principal, arguments).await
        }
        BoardTool::GetAttachment => {
            get_attachment::handle_get_attachment(ctx.store, ctx.data_dir, principal, arguments)
                .await
        }
        BoardTool::CreateTask => handle_create_task(ctx.store, principal, arguments).await,
        BoardTool::UpdateTask => {
            handle_update_task_with_liveness(&ctx.claim_runtime, principal, arguments).await
        }
        BoardTool::MoveTaskStatus => {
            handle_move_task_status_with_liveness(&ctx.claim_runtime, principal, arguments).await
        }
        BoardTool::AddComment => handle_add_comment(ctx.store, principal, arguments).await,
        BoardTool::AddEvidence => handle_add_evidence(ctx.store, principal, arguments).await,
        BoardTool::CreateRequest => handle_create_request(ctx.store, principal, arguments).await,
        BoardTool::CreateMilestone => {
            handle_create_milestone(ctx.store, principal, arguments).await
        }
        BoardTool::UpdateMilestone => {
            handle_update_milestone(ctx.store, principal, arguments).await
        }
        BoardTool::CreateTaskRelation => {
            handle_create_task_relation(ctx.store, principal, arguments).await
        }
        BoardTool::DeleteTaskRelation => {
            let result = handle_delete_task_relation(ctx.store, principal, arguments).await;
            if result.is_ok() {
                ctx.bus
                    .push(beamshift_core::change::ChangeSignal::for_project(
                        beamshift_core::change::ChangeTopic::Board,
                        principal.project_id.clone(),
                    ));
            }
            result
        }
        BoardTool::ListDrafts
        | BoardTool::GetDraft
        | BoardTool::AttachDraft
        | BoardTool::ScheduleCreate
        | BoardTool::ScheduleList
        | BoardTool::ScheduleUpdate
        | BoardTool::ScheduleCancel
        | BoardTool::SubagentListModels
        | BoardTool::SubagentSpawn
        | BoardTool::SubagentSendMessage
        | BoardTool::SubagentStop
        | BoardTool::SubagentList
        | BoardTool::SubagentGetResult
        | BoardTool::SubagentSubmitResult
        | BoardTool::SkillLoad
        | BoardTool::CodeReview
        | BoardTool::GitStatus
        | BoardTool::GitDiff
        | BoardTool::GitLog
        | BoardTool::GitShow
        | BoardTool::FsListDir
        | BoardTool::FsGlob
        | BoardTool::FsGrep => dispatch_auxiliary_tool(ctx, principal, tool, arguments).await,
        BoardTool::AddSnippet => {
            let result = snippets::handle_add_snippet(ctx.store, principal, arguments).await;
            if result.is_ok() {
                ctx.bus
                    .push(beamshift_core::change::ChangeSignal::for_project(
                        beamshift_core::change::ChangeTopic::Board,
                        principal.project_id.clone(),
                    ));
            }
            result
        }
        BoardTool::DeleteSnippet => {
            let result = snippets::handle_delete_snippet(ctx.store, principal, arguments).await;
            if result.is_ok() {
                ctx.bus
                    .push(beamshift_core::change::ChangeSignal::for_project(
                        beamshift_core::change::ChangeTopic::Board,
                        principal.project_id.clone(),
                    ));
            }
            result
        }
        BoardTool::ClaimTask => claims::handle_claim_task(ctx, principal, arguments).await,
        BoardTool::ReleaseClaim => claims::handle_release_claim(ctx, principal, arguments).await,
        BoardTool::ForceUnclaimTask => {
            claims::handle_force_unclaim_task(ctx, principal, arguments).await
        }
    }
}

async fn dispatch_auxiliary_tool(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
    tool: BoardTool,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    match tool {
        BoardTool::ListDrafts => drafts::handle_list_drafts(ctx.store, principal, arguments).await,
        BoardTool::GetDraft => {
            drafts::handle_get_draft(
                ctx.store,
                ctx.data_dir,
                &ctx.draft_renderer,
                principal,
                arguments,
            )
            .await
        }
        BoardTool::AttachDraft => {
            attach_draft::handle_attach_draft(ctx.store, ctx.data_dir, principal, arguments).await
        }
        BoardTool::ScheduleCreate => {
            schedule::handle_schedule_create(ctx, principal, arguments).await
        }
        BoardTool::ScheduleList => schedule::handle_schedule_list(ctx, principal, arguments).await,
        BoardTool::ScheduleUpdate => {
            schedule::handle_schedule_update(ctx, principal, arguments).await
        }
        BoardTool::ScheduleCancel => {
            schedule::handle_schedule_cancel(ctx, principal, arguments).await
        }
        BoardTool::SubagentListModels => {
            subagent::handle_subagent_list_models(ctx, principal, arguments).await
        }
        BoardTool::SubagentSpawn => {
            subagent::handle_subagent_spawn(ctx, principal, arguments).await
        }
        BoardTool::SubagentSendMessage => {
            subagent::handle_subagent_send_message(ctx, principal, arguments).await
        }
        BoardTool::SubagentStop => subagent::handle_subagent_stop(ctx, principal, arguments).await,
        BoardTool::SubagentList => subagent::handle_subagent_list(ctx, principal, arguments).await,
        BoardTool::SubagentGetResult => {
            subagent::handle_subagent_get_result(ctx, principal, arguments).await
        }
        BoardTool::SubagentSubmitResult => {
            subagent::handle_subagent_submit_result(ctx, principal, arguments).await
        }
        BoardTool::SkillLoad => skills::handle_skill_load(principal, arguments),
        BoardTool::CodeReview => code_review::handle_code_review(ctx, principal, arguments).await,
        BoardTool::GitStatus => git::handle_git_status(ctx, principal, arguments).await,
        BoardTool::GitDiff => git::handle_git_diff(ctx, principal, arguments).await,
        BoardTool::GitLog => git::handle_git_log(ctx, principal, arguments).await,
        BoardTool::GitShow => git::handle_git_show(ctx, principal, arguments).await,
        BoardTool::FsListDir => fs::handle_fs_list_dir(ctx, principal, arguments).await,
        BoardTool::FsGlob => fs::handle_fs_glob(ctx, principal, arguments).await,
        BoardTool::FsGrep => fs::handle_fs_grep(ctx, principal, arguments).await,
        _ => Err(ToolCallError::ToolNotAllowed(tool)),
    }
}

#[cfg(test)]
pub(crate) fn test_claim_runtime(store: &Arc<SqliteStore>) -> ClaimRuntime {
    ClaimRuntime::with_probe(
        Arc::clone(store),
        Arc::new(LiveClaimLivenessProbe {
            store: Arc::clone(store),
            manager_runner: None,
            manager_vms: None,
            daemon: None,
            mcp_auth: None,
        }),
        None,
        None,
    )
}

#[cfg(test)]
pub(crate) fn test_draft_renderer(data_dir: &Path) -> Arc<dyn DraftHtmlRenderer> {
    Arc::new(ChromiumDraftRenderer::new(data_dir, None))
}

#[cfg(test)]
async fn handle_get_overview(
    store: &Arc<SqliteStore>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    let runtime = test_claim_runtime(store);
    handle_get_overview_with_liveness(&runtime, principal, arguments).await
}

async fn handle_get_overview_with_liveness(
    claim_runtime: &ClaimRuntime,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    require_permission(principal, McpPermission::BoardTasksRead)?;
    require_permission(principal, McpPermission::BoardMilestonesRead)?;
    let args: GetOverviewArgs = parse_args(arguments)?;
    let status_filter = args.status.as_deref().map(parse_status).transpose()?;
    let track_filter = match args.track.as_deref() {
        None => TrackFilter::AllowedByPrincipal,
        Some("all") => TrackFilter::All,
        Some(raw) => TrackFilter::Exact(parse_track(raw)?),
    };
    let task_type_filter = args.task_type.as_deref().map(parse_task_type).transpose()?;
    let milestone_filter = args.milestone_id.map(MilestoneId::new);

    let store = Arc::clone(claim_runtime.store());
    let project_id = principal.project_id.clone();
    let role_id = principal.role_id;
    let (board, creators) = run_store(move || {
        let board = store.load_board(&project_id)?;
        let task_refs: Vec<&Task> = board.tasks.iter().collect();
        let creators = resolve_mcp_creators(&store, &project_id, role_id, &task_refs)?;
        Ok((board, creators))
    })
    .await?;
    let latest_cursor = board.latest_cursor;
    let keys = compute_task_keys(&board.tasks);
    let (counts, milestone_draft_counts) = compute_board_counts(&board, principal);

    let milestones = board
        .milestones
        .iter()
        .map(|milestone| {
            let draft_count = milestone_draft_counts
                .get(&milestone.id)
                .copied()
                .unwrap_or(0);
            MilestoneOutput::from_milestone(milestone, Some(draft_count))
        })
        .collect();
    let filtered_tasks: Vec<&Task> = board
        .tasks
        .iter()
        .filter(|task| status_filter.is_none_or(|wanted| task.status == wanted))
        .filter(|task| match track_filter {
            TrackFilter::All => true,
            TrackFilter::AllowedByPrincipal => principal.allows_track(task.track),
            TrackFilter::Exact(wanted) => task.track == wanted,
        })
        .filter(|task| task_type_filter.is_none_or(|wanted| task.task_type == wanted))
        .filter(|task| milestone_filter.is_none_or(|wanted| task.milestone_id == Some(wanted)))
        .collect();
    let visible_task_ids: HashSet<TaskId> = filtered_tasks.iter().map(|task| task.id).collect();
    let mut claims_by_task = claims::load_claim_outputs_for_tasks(
        claim_runtime,
        &principal.project_id,
        Some(&visible_task_ids),
    )
    .await?;
    let tasks = filtered_tasks
        .into_iter()
        .map(|task| {
            let count = counts.get(&task.id).copied().unwrap_or_default();
            OverviewTaskOutput {
                id: task.id.as_i64(),
                key: keys
                    .get(&task.id)
                    .cloned()
                    .unwrap_or_else(|| task.id.display_key()),
                title: task.title.clone(),
                status: task.status.as_str(),
                stored_status: task.stored_status.map(TaskStatus::as_str),
                paused_by_parent: task.paused_by_parent,
                track: task.track.as_str(),
                task_type: task.task_type.as_str(),
                milestone_id: task.milestone_id.map(MilestoneId::as_i64),
                parent_task_id: task.parent_task_id.map(TaskId::as_i64),
                subtask_count: count.subtasks,
                draft_count: count.drafts,
                comment_count: count.comments,
                evidence_count: count.evidence,
                open_request_count: count.open_requests,
                relation_count: count.relations,
                claim: claims_by_task.remove(&task.id),
                created_by: types::TaskCreatorOutput::from_task(task, &creators),
            }
        })
        .collect();

    encode_json_result(&OverviewOutput {
        latest_cursor,
        milestones,
        tasks,
    })
}

async fn handle_get_changes(
    store: &Arc<SqliteStore>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    require_permission(principal, McpPermission::BoardTasksRead)?;
    let args: GetChangesArgs = parse_args(arguments)?;
    let limit = args
        .limit
        .unwrap_or(DEFAULT_CHANGES_LIMIT)
        .clamp(1, MAX_CHANGES_LIMIT);
    let filter_task_id = args.task_id.map(TaskId::new);
    let exclude_self = args.exclude_self.unwrap_or(false);

    let store_for_page = Arc::clone(store);
    let principal_for_page = principal.clone();
    let page = run_store(move || {
        query_board_changes_page(
            &store_for_page,
            &ChangesQuery {
                principal: &principal_for_page,
                after_cursor: args.after_cursor,
                limit,
                filter_task_id,
                exclude_self,
            },
        )
    })
    .await?;
    let revocations =
        claims::consume_pending_revocation_outputs(store, principal, filter_task_id).await?;

    encode_json_result(&BoardChangesOutput::from_page(&page, revocations))
}

fn build_subtask_output(
    child: &Task,
    keys: &HashMap<TaskId, String>,
    claim: Option<ClaimOutput>,
    creators: &types::McpCreatorContext,
) -> SubtaskOutput {
    SubtaskOutput {
        id: child.id.as_i64(),
        key: keys
            .get(&child.id)
            .cloned()
            .unwrap_or_else(|| child.id.display_key()),
        title: child.title.clone(),
        status: child.status.as_str(),
        stored_status: child.stored_status.map(TaskStatus::as_str),
        paused_by_parent: child.paused_by_parent,
        track: child.track.as_str(),
        task_type: child.task_type.as_str(),
        milestone_id: child.milestone_id.map(MilestoneId::as_i64),
        claim,
        created_by: types::TaskCreatorOutput::from_task(child, creators),
    }
}

pub(super) fn resolve_mcp_creators(
    store: &SqliteStore,
    project_id: &beamshift_core::project::ProjectId,
    role_id: Option<beamshift_core::access::RoleId>,
    tasks: &[&Task],
) -> Result<types::McpCreatorContext, StoreError> {
    let visibility = match role_id {
        Some(role_id) => match store.effective_role_permissions(role_id)? {
            Some(effective) => types::McpCreatorVisibility {
                can_read_manager: effective
                    .allows_project(Permission::ProjectManagerRead, project_id),
                can_read_coding: effective.allows_project(Permission::ProjectVmRead, project_id),
            },
            None => types::McpCreatorVisibility::default(),
        },
        None => types::McpCreatorVisibility::default(),
    };
    if !visibility.can_read_manager && !visibility.can_read_coding {
        return Ok(types::McpCreatorContext {
            visibility,
            titles: HashMap::new(),
        });
    }
    let requests: Vec<_> = tasks
        .iter()
        .filter_map(|task| {
            task.created_by
                .as_ref()
                .and_then(|creator| creator.conversation)
                .filter(|conv| visibility.allows(conv.kind()))
                .map(|conv| (conv.id(), conv.kind()))
        })
        .collect();
    let titles = store.resolve_project_conversation_titles(project_id, &requests)?;
    Ok(types::McpCreatorContext { visibility, titles })
}

fn build_relation_output_from_keys(
    rel: &TaskRelation,
    keys: &HashMap<TaskId, String>,
) -> RelationOutput {
    RelationOutput::from_relation(
        rel,
        keys.get(&rel.from_task_id)
            .cloned()
            .unwrap_or_else(|| rel.from_task_id.display_key()),
        keys.get(&rel.to_task_id)
            .cloned()
            .unwrap_or_else(|| rel.to_task_id.display_key()),
    )
}

#[cfg(test)]
async fn handle_get_task(
    store: &Arc<SqliteStore>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    let runtime = test_claim_runtime(store);
    handle_get_task_with_liveness(&runtime, principal, arguments).await
}

fn collect_task_and_subtask_ids(board: &ProjectBoard, task_id: TaskId) -> HashSet<TaskId> {
    let mut ids = HashSet::new();
    ids.extend([task_id]);
    for candidate in &board.tasks {
        if candidate.parent_task_id == Some(task_id) {
            ids.extend([candidate.id]);
        }
    }
    ids
}

async fn handle_get_task_with_liveness(
    claim_runtime: &ClaimRuntime,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    require_permission(principal, McpPermission::BoardTasksRead)?;
    let args: GetTaskArgs = parse_args(arguments)?;
    let task_id = TaskId::new(args.task_id);

    let store = Arc::clone(claim_runtime.store());
    let project_id = principal.project_id.clone();
    let role_id = principal.role_id;
    let (board, creators) = run_store(move || {
        let board = store.load_board(&project_id)?;
        let relevant_tasks: Vec<&Task> = board
            .tasks
            .iter()
            .filter(|candidate| {
                candidate.id == task_id || candidate.parent_task_id == Some(task_id)
            })
            .collect();
        let creators = resolve_mcp_creators(&store, &project_id, role_id, &relevant_tasks)?;
        Ok((board, creators))
    })
    .await?;
    let keys = compute_task_keys(&board.tasks);
    let task = board
        .tasks
        .iter()
        .find(|candidate| candidate.id == task_id)
        .ok_or(ToolCallError::TaskNotFound)?;

    let relevant_ids = collect_task_and_subtask_ids(&board, task_id);
    let claims_by_task = claims::load_claim_outputs_for_tasks(
        claim_runtime,
        &principal.project_id,
        Some(&relevant_ids),
    )
    .await?;
    let revocations =
        claims::load_pending_revocation_outputs(claim_runtime.store(), principal, Some(task_id))
            .await?;

    let detail = build_task_detail_output(
        &board,
        task,
        principal,
        &keys,
        claims_by_task,
        &creators,
        revocations,
    );
    encode_json_result(&detail)
}

fn build_task_detail_output(
    board: &ProjectBoard,
    task: &Task,
    principal: &McpPrincipal,
    keys: &HashMap<TaskId, String>,
    mut claims_by_task: HashMap<TaskId, ClaimOutput>,
    creators: &types::McpCreatorContext,
    revocations: Vec<types::ClaimRevocationOutput>,
) -> TaskDetailOutput {
    let task_id = task.id;
    let subtasks = board
        .tasks
        .iter()
        .filter(|candidate| candidate.parent_task_id == Some(task_id))
        .map(|child| build_subtask_output(child, keys, claims_by_task.remove(&child.id), creators))
        .collect();
    let relations = board
        .task_relations
        .iter()
        .filter(|rel| rel.from_task_id == task_id || rel.to_task_id == task_id)
        .map(|rel| build_relation_output_from_keys(rel, keys))
        .collect();
    let snippets = board
        .task_snippets
        .iter()
        .filter(|snippet| snippet.task_id == task_id)
        .map(SnippetOutput::from)
        .collect();
    let drafts = drafts::visible_task_drafts(board, task_id, principal);
    let comments = principal
        .has_permission(McpPermission::BoardCommentsRead)
        .then(|| {
            board
                .comments
                .iter()
                .filter(|c| c.task_id == task_id)
                .map(CommentOutput::from)
                .collect()
        });
    let evidence = principal
        .has_permission(McpPermission::BoardEvidenceRead)
        .then(|| {
            board
                .evidence
                .iter()
                .filter(|item| item.task_id == task_id)
                .map(EvidenceOutput::from)
                .collect()
        });
    let requests = principal
        .has_permission(McpPermission::BoardRequestsRead)
        .then(|| {
            board
                .requests
                .iter()
                .filter(|req| req.task_id == task_id)
                .map(RequestOutput::from)
                .collect()
        });

    TaskDetailOutput {
        id: task.id.as_i64(),
        key: keys
            .get(&task.id)
            .cloned()
            .unwrap_or_else(|| task.id.display_key()),
        title: task.title.clone(),
        description: task.description.clone(),
        status: task.status.as_str(),
        stored_status: task.stored_status.map(TaskStatus::as_str),
        paused_by_parent: task.paused_by_parent,
        track: task.track.as_str(),
        task_type: task.task_type.as_str(),
        milestone_id: task.milestone_id.map(MilestoneId::as_i64),
        parent_task_id: task.parent_task_id.map(TaskId::as_i64),
        claim: claims_by_task.remove(&task.id),
        created_by: types::TaskCreatorOutput::from_task(task, creators),
        revocations,
        created_at: task.created_at,
        updated_at: task.updated_at,
        subtasks,
        relations,
        snippets,
        drafts,
        comments,
        evidence,
        requests,
    }
}

async fn handle_create_task(
    store: &Arc<SqliteStore>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    require_permission(principal, McpPermission::BoardTasksCreate)?;
    let args: CreateTaskArgs = parse_args(arguments)?;
    let title = validate_board_title(&args.title).map_err(ToolCallError::Title)?;
    let description = validate_board_description(args.description.as_deref().unwrap_or(""))
        .map_err(ToolCallError::Description)?;
    let requested_track = args.track.as_deref().map(parse_track).transpose()?;
    let task_type = args.task_type.as_deref().map(parse_task_type).transpose()?;
    let parent_task_id = args.parent_task_id.map(TaskId::new);
    if parent_task_id.is_none() {
        let track = requested_track.unwrap_or(TaskTrack::Manual);
        if track == TaskTrack::Orchestrated {
            require_permission(principal, McpPermission::BoardTasksSetTrack)?;
        }
        if !principal.allows_track(track) {
            return Err(ToolCallError::TrackNotAllowedForCreate(track));
        }
    }
    let status = if parent_task_id.is_some() {
        let requested = args.status.as_deref().map(parse_status).transpose()?;
        if !principal.allows_create_subtask(requested) {
            return Err(ToolCallError::CreateStatusNotAllowed(
                requested.unwrap_or(TaskStatus::Recorded),
            ));
        }
        requested
    } else {
        let requested = match args.status.as_deref() {
            Some(raw) => parse_status(raw)?,
            None => TaskStatus::Recorded,
        };
        if !principal.allows_create_status(requested) {
            return Err(ToolCallError::CreateStatusNotAllowed(requested));
        }
        Some(requested)
    };

    let guard = principal.task_write_guard(false);
    let input = NewTask {
        project_id: principal.project_id.clone(),
        parent_task_id,
        milestone_id: args.milestone_id.map(MilestoneId::new),
        title,
        description,
        status,
        track: requested_track,
        task_type,
    };
    let store = Arc::clone(store);
    let project_id = principal.project_id.clone();
    let role_id = principal.role_id;
    let (created, creators) = run_store(move || {
        let created = store.create_task(&input, Some(&guard))?;
        let creators = resolve_mcp_creators(&store, &project_id, role_id, &[&created])?;
        Ok((created, creators))
    })
    .await?;

    encode_json_result(&TaskMutationOutput::from_task_with_creators(
        &created, &creators,
    ))
}

#[cfg(test)]
async fn handle_update_task(
    store: &Arc<SqliteStore>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    let runtime = test_claim_runtime(store);
    handle_update_task_with_liveness(&runtime, principal, arguments).await
}

async fn handle_update_task_with_liveness(
    claim_runtime: &ClaimRuntime,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    if !BoardTool::UpdateTask.is_visible_to(principal) {
        return Err(ToolCallError::ToolNotAllowed(BoardTool::UpdateTask));
    }
    let args: UpdateTaskArgs = parse_args(arguments)?;
    let edits_fields = args.title.is_some()
        || args.description.is_some()
        || args.task_type.is_some()
        || args.milestone_id.is_changed()
        || args.parent_task_id.is_changed();
    if !edits_fields && args.status.is_none() && args.track.is_none() {
        return Err(ToolCallError::NoFieldsToUpdate);
    }
    if edits_fields {
        require_permission(principal, McpPermission::BoardTasksEditFields)?;
    }
    let title = args
        .title
        .as_deref()
        .map(validate_board_title)
        .transpose()
        .map_err(ToolCallError::Title)?;
    let description = args
        .description
        .as_deref()
        .map(validate_board_description)
        .transpose()
        .map_err(ToolCallError::Description)?;
    let status = match args.status.as_deref() {
        Some(raw) => {
            require_permission(principal, McpPermission::BoardTasksMoveStatus)?;
            let parsed = parse_status(raw)?;
            if !principal.allows_any_target_status(parsed) {
                return Err(ToolCallError::TargetStatusNotAllowed(parsed));
            }
            Some(parsed)
        }
        None => None,
    };
    let track = args.track.as_deref().map(parse_track).transpose()?;
    let task_type = args.task_type.as_deref().map(parse_task_type).transpose()?;

    let task_id = TaskId::new(args.task_id);
    claims::ensure_no_live_foreign_claim(
        claim_runtime,
        principal,
        task_id,
        status,
        track.is_some(),
        args.parent_task_id.is_changed(),
    )
    .await?;
    let parent_changed = args.parent_task_id.is_changed();
    let parent_task_patch = args.parent_task_id.into_field_patch(TaskId::new);
    if status == Some(TaskStatus::InReview) {
        review_git::ensure_clean_git_for_in_review(
            claim_runtime,
            principal,
            task_id,
            parent_task_patch,
        )
        .await?;
    }
    let guard = principal.task_write_guard(status.is_some() || parent_changed);
    let patch = TaskPatch {
        title,
        description,
        status,
        track,
        task_type,
        milestone_id: args.milestone_id.into_field_patch(MilestoneId::new),
        parent_task_id: parent_task_patch,
    };
    let store = Arc::clone(claim_runtime.store());
    let project_id = principal.project_id.clone();
    let role_id = principal.role_id;
    let (updated, creators) = run_store(move || {
        let updated = store.update_task(task_id, &patch, Some(&guard))?;
        let creators = resolve_mcp_creators(&store, &project_id, role_id, &[&updated])?;
        Ok((updated, creators))
    })
    .await?;

    encode_json_result(&TaskMutationOutput::from_task_with_creators(
        &updated, &creators,
    ))
}

#[cfg(test)]
async fn handle_move_task_status(
    store: &Arc<SqliteStore>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    let runtime = test_claim_runtime(store);
    handle_move_task_status_with_liveness(&runtime, principal, arguments).await
}

async fn handle_move_task_status_with_liveness(
    claim_runtime: &ClaimRuntime,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    require_permission(principal, McpPermission::BoardTasksMoveStatus)?;
    let args: MoveTaskStatusArgs = parse_args(arguments)?;
    let status = parse_status(&args.status)?;
    if !principal.allows_any_target_status(status) {
        return Err(ToolCallError::TargetStatusNotAllowed(status));
    }

    let task_id = TaskId::new(args.task_id);
    claims::ensure_no_live_foreign_claim(
        claim_runtime,
        principal,
        task_id,
        Some(status),
        false,
        false,
    )
    .await?;
    if status == TaskStatus::InReview {
        review_git::ensure_clean_git_for_in_review(
            claim_runtime,
            principal,
            task_id,
            FieldPatch::Unchanged,
        )
        .await?;
    }
    let guard = principal.task_write_guard(true);
    let patch = TaskPatch {
        status: Some(status),
        ..TaskPatch::default()
    };
    let store = Arc::clone(claim_runtime.store());
    let project_id = principal.project_id.clone();
    let role_id = principal.role_id;
    let (updated, creators) = run_store(move || {
        let updated = store.update_task(task_id, &patch, Some(&guard))?;
        let creators = resolve_mcp_creators(&store, &project_id, role_id, &[&updated])?;
        Ok((updated, creators))
    })
    .await?;

    encode_json_result(&TaskMutationOutput::from_task_with_creators(
        &updated, &creators,
    ))
}

async fn handle_add_comment(
    store: &Arc<SqliteStore>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    let args: AddCommentArgs = parse_args(arguments)?;
    if args.parent_comment_id.is_some() {
        require_permission(principal, McpPermission::BoardCommentsReply)?;
    } else if !principal.has_permission(McpPermission::BoardCommentsCreate) {
        return Err(ToolCallError::ReplyRequiresParentComment);
    }

    let author = BoardAuthor::new(AuthorKind::Agent, &principal.author_label)
        .map_err(ToolCallError::Author)?;
    let input = NewTaskComment::new(
        args.parent_comment_id.map(TaskCommentId::new),
        author,
        args.body,
    )
    .map_err(ToolCallError::Comment)?;
    let task_id = TaskId::new(args.task_id);
    let guard = principal.task_write_guard(false);
    let store = Arc::clone(store);
    let created =
        run_store(move || store.create_task_comment(task_id, &input, Some(&guard))).await?;

    encode_json_result(&CommentOutput::from(&created))
}

async fn handle_add_evidence(
    store: &Arc<SqliteStore>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    require_permission(principal, McpPermission::BoardEvidenceWrite)?;
    let args: AddEvidenceArgs = parse_args(arguments)?;
    let kind = args
        .kind
        .parse::<TaskEvidenceKind>()
        .map_err(ToolCallError::InvalidEvidenceKind)?;
    let author = BoardAuthor::new(AuthorKind::Agent, &principal.author_label)
        .map_err(ToolCallError::Author)?;
    let input = NewTaskEvidence::new(
        kind,
        &args.title,
        args.summary.unwrap_or_default(),
        args.reference.as_deref().unwrap_or(""),
        author,
    )
    .map_err(ToolCallError::Evidence)?;
    let task_id = TaskId::new(args.task_id);
    let guard = principal.task_write_guard(false);
    let store = Arc::clone(store);
    let created =
        run_store(move || store.create_task_evidence(task_id, &input, Some(&guard))).await?;

    encode_json_result(&EvidenceOutput::from(&created))
}

async fn handle_create_request(
    store: &Arc<SqliteStore>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    require_permission(principal, McpPermission::BoardRequestsCreate)?;
    let args: CreateRequestArgs = parse_args(arguments)?;
    let author = BoardAuthor::new(AuthorKind::Agent, &principal.author_label)
        .map_err(ToolCallError::Author)?;
    let input = NewTaskRequest::new(&args.question, author).map_err(ToolCallError::Request)?;
    let task_id = TaskId::new(args.task_id);
    let guard = principal.task_write_guard(false);
    let store = Arc::clone(store);
    let created =
        run_store(move || store.create_task_request(task_id, &input, Some(&guard))).await?;

    encode_json_result(&RequestOutput::from(&created))
}

async fn handle_create_milestone(
    store: &Arc<SqliteStore>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    require_permission(principal, McpPermission::BoardMilestonesWrite)?;
    let args: CreateMilestoneArgs = parse_args(arguments)?;
    let title = validate_board_title(&args.title).map_err(ToolCallError::Title)?;
    let description = validate_board_description(args.description.as_deref().unwrap_or(""))
        .map_err(ToolCallError::Description)?;
    let input = NewMilestone {
        project_id: principal.project_id.clone(),
        title,
        description,
    };
    let store = Arc::clone(store);
    let actor = principal.event_actor();
    let created = run_store(move || store.create_milestone(&input, &actor)).await?;

    encode_json_result(&MilestoneOutput::from_milestone(&created, None))
}

async fn handle_update_milestone(
    store: &Arc<SqliteStore>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    require_permission(principal, McpPermission::BoardMilestonesWrite)?;
    let args: UpdateMilestoneArgs = parse_args(arguments)?;
    if args.title.is_none() && args.description.is_none() {
        return Err(ToolCallError::NoFieldsToUpdate);
    }
    let title = args
        .title
        .as_deref()
        .map(validate_board_title)
        .transpose()
        .map_err(ToolCallError::Title)?;
    let description = args
        .description
        .as_deref()
        .map(validate_board_description)
        .transpose()
        .map_err(ToolCallError::Description)?;
    let milestone_id = MilestoneId::new(args.milestone_id);
    let expected_project = principal.project_id.clone();
    let patch = MilestonePatch { title, description };
    let store = Arc::clone(store);
    let actor = principal.event_actor();
    let updated = run_store(move || {
        store.update_milestone(milestone_id, Some(&expected_project), &patch, &actor)
    })
    .await?;

    encode_json_result(&MilestoneOutput::from_milestone(&updated, None))
}

async fn handle_create_task_relation(
    store: &Arc<SqliteStore>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    require_permission(principal, McpPermission::BoardTasksEditFields)?;
    let args: CreateTaskRelationArgs = parse_args(arguments)?;
    let kind = args
        .kind
        .parse::<TaskRelationKind>()
        .map_err(ToolCallError::InvalidRelationKind)?;
    let guard = principal.task_write_guard(false);
    let input = NewTaskRelation {
        project_id: principal.project_id.clone(),
        from_task_id: TaskId::new(args.from_task_id),
        to_task_id: TaskId::new(args.to_task_id),
        kind,
    };
    let store = Arc::clone(store);
    let output = run_store(move || {
        let created = store.create_task_relation(&input, Some(&guard))?;
        build_relation_output(&store, &created)
    })
    .await?;

    encode_json_result(&output)
}

async fn handle_delete_task_relation(
    store: &Arc<SqliteStore>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    require_permission(principal, McpPermission::BoardTasksEditFields)?;
    let args: DeleteTaskRelationArgs = parse_args(arguments)?;
    let relation_id = TaskRelationId::new(args.relation_id);
    let guard = principal.task_write_guard(false);
    let store = Arc::clone(store);
    let deleted = run_store(move || {
        let Some(removed) = store.delete_task_relation(relation_id, Some(&guard))? else {
            return Ok(None);
        };
        build_relation_output(&store, &removed).map(Some)
    })
    .await?;
    let Some(output) = deleted else {
        return Err(ToolCallError::RelationNotFound);
    };

    encode_json_result(&output)
}

fn resolve_task_display_key(store: &SqliteStore, task_id: TaskId) -> Result<String, StoreError> {
    let Some(task) = store.get_task(task_id)? else {
        return Ok(task_id.display_key());
    };
    Ok(task.display_key())
}

fn build_relation_output(
    store: &SqliteStore,
    relation: &TaskRelation,
) -> Result<RelationOutput, StoreError> {
    let from_task_key = resolve_task_display_key(store, relation.from_task_id)?;
    let to_task_key = resolve_task_display_key(store, relation.to_task_id)?;
    Ok(RelationOutput::from_relation(
        relation,
        from_task_key,
        to_task_key,
    ))
}

fn encode_json_result<T: serde::Serialize>(value: &T) -> Result<CallToolResult, ToolCallError> {
    CallToolResult::json_ok(value).map_err(ToolCallError::SerializeOutput)
}

async fn run_store<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, StoreError> + Send + 'static,
) -> Result<T, ToolCallError> {
    task::spawn_blocking(work)
        .await
        .map_err(ToolCallError::StorageJoin)?
        .map_err(ToolCallError::Store)
}

fn require_permission(
    principal: &McpPrincipal,
    permission: McpPermission,
) -> Result<(), ToolCallError> {
    if principal.has_permission(permission) {
        Ok(())
    } else {
        Err(ToolCallError::MissingPermission(permission))
    }
}

fn parse_args<T: DeserializeOwned>(arguments: Option<Value>) -> Result<T, ToolCallError> {
    let raw = arguments.unwrap_or_else(|| Value::Object(Map::new()));
    serde_json::from_value(raw).map_err(ToolCallError::InvalidArgs)
}

fn parse_status(raw: &str) -> Result<TaskStatus, ToolCallError> {
    raw.parse::<TaskStatus>()
        .map_err(ToolCallError::InvalidStatus)
}

fn parse_track(raw: &str) -> Result<TaskTrack, ToolCallError> {
    raw.parse::<TaskTrack>()
        .map_err(ToolCallError::InvalidTrack)
}

fn parse_task_type(raw: &str) -> Result<TaskType, ToolCallError> {
    raw.parse::<TaskType>()
        .map_err(ToolCallError::InvalidTaskType)
}

#[derive(Clone, Copy)]
enum TrackFilter {
    All,
    AllowedByPrincipal,
    Exact(TaskTrack),
}

#[derive(Default, Clone, Copy)]
struct TaskCounts {
    subtasks: usize,
    drafts: usize,
    comments: usize,
    evidence: usize,
    open_requests: usize,
    relations: usize,
}

fn compute_task_keys(tasks: &[Task]) -> HashMap<TaskId, String> {
    let mut keys = HashMap::with_capacity(tasks.len());
    for task in tasks {
        if keys.insert(task.id, task.display_key()).is_some() {
            error!(
                task_id = task.id.as_i64(),
                "duplicate task id in board snapshot"
            );
        }
    }
    keys
}

fn compute_board_counts(
    board: &ProjectBoard,
    principal: &McpPrincipal,
) -> (HashMap<TaskId, TaskCounts>, HashMap<MilestoneId, usize>) {
    let mut counts: HashMap<TaskId, TaskCounts> = HashMap::with_capacity(board.tasks.len());
    let mut milestone_drafts: HashMap<MilestoneId, usize> =
        HashMap::with_capacity(board.milestones.len());
    for task in &board.tasks {
        if let Some(parent_id) = task.parent_task_id {
            counts.entry(parent_id).or_default().subtasks += 1;
        }
    }
    if principal.has_permission(McpPermission::BoardDraftsRead) {
        let tasks_by_id = index_task_scopes(&board.tasks, &principal.project_id);
        for draft in &board.drafts {
            if !is_draft_authorized_in_snapshot(draft, principal, &tasks_by_id) {
                continue;
            }
            match draft.target {
                DraftTarget::Task(task_id) => {
                    counts.entry(task_id).or_default().drafts += 1;
                }
                DraftTarget::Milestone(milestone_id) => {
                    *milestone_drafts.entry(milestone_id).or_insert(0) += 1;
                }
            }
        }
    }
    if principal.has_permission(McpPermission::BoardCommentsRead) {
        for comment in &board.comments {
            counts.entry(comment.task_id).or_default().comments += 1;
        }
    }
    if principal.has_permission(McpPermission::BoardEvidenceRead) {
        for item in &board.evidence {
            counts.entry(item.task_id).or_default().evidence += 1;
        }
    }
    if principal.has_permission(McpPermission::BoardRequestsRead) {
        for request in &board.requests {
            if request.status == TaskRequestStatus::Open {
                counts.entry(request.task_id).or_default().open_requests += 1;
            }
        }
    }
    for relation in &board.task_relations {
        counts.entry(relation.from_task_id).or_default().relations += 1;
        counts.entry(relation.to_task_id).or_default().relations += 1;
    }
    (counts, milestone_drafts)
}
