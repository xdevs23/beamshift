// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::num::TryFromIntError;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::str::Utf8Error;
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use beamshift_core::board::{
    BoardStore, MilestoneId, NewMilestone, NewTask, TaskId, TaskStatus, TaskTrack,
};
use beamshift_core::board_draft::{
    BoardDraftRejection, DraftDecision, DraftDecisionAction, DraftId, DraftKind, DraftStatus,
    DraftTarget, NewBoardDraft,
};
use beamshift_core::board_event::BoardEventActor;
use beamshift_core::ledger::ConversationId;
use beamshift_core::mcp_auth::{McpPermission, McpPrincipal, McpRole, McpSubject};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_store::{SqliteStore, StoreError};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::bus::ChangeHub;
use crate::draft_storage::{ManagedDraftName, stream_reader_to_managed_draft};

use super::drafts::{handle_get_draft, handle_list_drafts};
use super::media::MAX_MCP_TEXT_BYTES;
use super::types::{CallToolResult, ToolContent};
use super::{BoardTool, McpToolContext, ToolCallError, ToolInvocation, call_tool, list_tools};

#[derive(Debug)]
enum DraftReadTestError {
    Io(io::Error),
    Store(StoreError),
    Json(serde_json::Error),
    Draft(BoardDraftRejection),
    IntConv(TryFromIntError),
    Utf8(Utf8Error),
    SubagentRuntime(crate::subagent_manager::test_support::TestSubagentRuntimeError),
    UnexpectedOutcome(&'static str),
}

impl fmt::Display for DraftReadTestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(formatter),
            Self::Store(err) => err.fmt(formatter),
            Self::Json(err) => err.fmt(formatter),
            Self::Draft(err) => err.fmt(formatter),
            Self::IntConv(err) => err.fmt(formatter),
            Self::Utf8(err) => err.fmt(formatter),
            Self::SubagentRuntime(err) => err.fmt(formatter),
            Self::UnexpectedOutcome(msg) => formatter.write_str(msg),
        }
    }
}

impl Error for DraftReadTestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Store(err) => Some(err),
            Self::Json(err) => Some(err),
            Self::Draft(err) => Some(err),
            Self::IntConv(err) => Some(err),
            Self::Utf8(err) => Some(err),
            Self::SubagentRuntime(err) => Some(err),
            Self::UnexpectedOutcome(_) => None,
        }
    }
}

impl From<io::Error> for DraftReadTestError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<StoreError> for DraftReadTestError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

impl From<serde_json::Error> for DraftReadTestError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err)
    }
}

impl From<BoardDraftRejection> for DraftReadTestError {
    fn from(err: BoardDraftRejection) -> Self {
        Self::Draft(err)
    }
}

impl From<crate::subagent_manager::test_support::TestSubagentRuntimeError> for DraftReadTestError {
    fn from(err: crate::subagent_manager::test_support::TestSubagentRuntimeError) -> Self {
        Self::SubagentRuntime(err)
    }
}

impl From<TryFromIntError> for DraftReadTestError {
    fn from(err: TryFromIntError) -> Self {
        Self::IntConv(err)
    }
}

impl From<Utf8Error> for DraftReadTestError {
    fn from(err: Utf8Error) -> Self {
        Self::Utf8(err)
    }
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, io::Error> {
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
                "failed to clean up draft read test temp directory"
            );
        }
    }
}

#[derive(Deserialize)]
struct DraftMetaPayload {
    id: i64,
    task_id: Option<i64>,
    milestone_id: Option<i64>,
    kind: String,
    #[serde(default)]
    slug: Option<String>,
    title: String,
    file_path: String,
    author: String,
    status: String,
    stored_status: String,
    #[serde(default)]
    superseded_by: Option<i64>,
    feedback: String,
    created_at: i64,
    updated_at: i64,
    decided_at: Option<i64>,
}

#[derive(Deserialize)]
struct ListDraftsPayload {
    drafts: Vec<DraftMetaPayload>,
}

#[derive(Deserialize)]
struct DraftTextPayload {
    id: i64,
    task_id: Option<i64>,
    milestone_id: Option<i64>,
    kind: String,
    #[serde(default)]
    slug: Option<String>,
    title: String,
    file_path: String,
    status: String,
    stored_status: String,
    #[serde(default)]
    superseded_by: Option<i64>,
    media_type: String,
    size_bytes: u64,
    offset_bytes: u64,
    truncated: bool,
    next_offset_bytes: Option<u64>,
    content: String,
}

#[derive(Deserialize)]
struct DraftImageMetaPayload {
    id: i64,
    file_path: String,
    media_type: String,
    size_bytes: u64,
}

#[derive(Deserialize)]
struct DraftBinaryMetaPayload {
    id: i64,
    file_path: String,
    media_type: String,
    size_bytes: u64,
    reason: String,
}

#[derive(Deserialize)]
struct OverviewMilestonePayload {
    id: i64,
    draft_count: usize,
}

#[derive(Deserialize)]
struct OverviewTaskPayload {
    id: i64,
    draft_count: usize,
}

#[derive(Deserialize)]
struct OverviewWithDraftCountsPayload {
    milestones: Vec<OverviewMilestonePayload>,
    tasks: Vec<OverviewTaskPayload>,
}

struct DraftFixture {
    dir: TempDirGuard,
    project_root: PathBuf,
    store: Arc<SqliteStore>,
    project_id: ProjectId,
    other_project_id: ProjectId,
    milestone_alpha: MilestoneId,
    milestone_beta: MilestoneId,
    orch_parent: TaskId,
    orch_sub: TaskId,
    orch_other: TaskId,
    manual_task: TaskId,
    other_project_task: TaskId,
}

struct FixtureTasks {
    orch_parent: TaskId,
    orch_sub: TaskId,
    orch_other: TaskId,
    manual_task: TaskId,
    other_project_task: TaskId,
}

struct SeededDraftSet {
    parent: DraftId,
    sub: DraftId,
    other_orch: DraftId,
    manual: DraftId,
    alpha_milestone: DraftId,
    beta_milestone: DraftId,
    foreign: DraftId,
}

struct ManagedDraftInput<'a> {
    project_id: &'a ProjectId,
    target: DraftTarget,
    kind: DraftKind,
    title: &'a str,
    display_path: &'a str,
    bytes: &'a [u8],
}

fn principal(project_id: &ProjectId, role: McpRole) -> McpPrincipal {
    McpPrincipal::for_role(
        String::from("jti-draft-test"),
        McpSubject::ManagerConversation(ConversationId::new(1)),
        project_id.clone(),
        role,
        String::from("Test Agent"),
    )
}

async fn invoke_tool(
    store: &Arc<SqliteStore>,
    data_dir: &Path,
    actor: &McpPrincipal,
    tool: BoardTool,
    arguments: Value,
) -> Result<CallToolResult, DraftReadTestError> {
    let (bus, tabs_signal) = ChangeHub::new();
    drop(tabs_signal);
    let bus = Arc::new(bus);
    let runtime = crate::subagent_manager::test_support::TestSubagentRuntime::new_with_store(
        data_dir,
        Arc::clone(store),
        Arc::clone(&bus),
    )
    .await?;
    let schedule_notify = tokio::sync::Notify::new();
    let ctx = McpToolContext {
        store,
        data_dir,
        bus: &bus,
        schedule_notify: &schedule_notify,
        subagents: &runtime.subagents,
        claim_runtime: super::test_claim_runtime(store),
        draft_renderer: super::test_draft_renderer(data_dir),
    };
    let outcome = match call_tool(&ctx, actor, tool.as_str(), Some(arguments)).await {
        ToolInvocation::Result(result) => Ok(result),
        ToolInvocation::UnknownTool(_) => Err(DraftReadTestError::UnexpectedOutcome(
            "unexpected unknown tool",
        )),
    };
    runtime.shutdown().await;
    outcome
}

async fn call_ok_json<T: serde::de::DeserializeOwned>(
    store: &Arc<SqliteStore>,
    data_dir: &Path,
    actor: &McpPrincipal,
    tool: BoardTool,
    arguments: Value,
) -> Result<T, DraftReadTestError> {
    let result = invoke_tool(store, data_dir, actor, tool, arguments).await?;
    assert_ne!(result.is_error, Some(true));
    let Some(ToolContent::Text { text }) = result.content.into_iter().next() else {
        return Err(DraftReadTestError::UnexpectedOutcome(
            "missing text content",
        ));
    };
    Ok(serde_json::from_str(&text)?)
}

async fn call_err_text(
    store: &Arc<SqliteStore>,
    data_dir: &Path,
    actor: &McpPrincipal,
    tool: BoardTool,
    arguments: Value,
) -> Result<String, DraftReadTestError> {
    let result = invoke_tool(store, data_dir, actor, tool, arguments).await?;
    assert_eq!(result.is_error, Some(true));
    let Some(ToolContent::Text { text }) = result.content.into_iter().next() else {
        return Err(DraftReadTestError::UnexpectedOutcome("missing error text"));
    };
    Ok(text)
}

fn seed_fixture_tasks(
    store: &SqliteStore,
    project_id: &ProjectId,
    other_project_id: &ProjectId,
    milestone_alpha: MilestoneId,
    milestone_beta: MilestoneId,
) -> Result<FixtureTasks, DraftReadTestError> {
    let orch_parent = store
        .create_task(
            &NewTask {
                project_id: project_id.clone(),
                parent_task_id: None,
                milestone_id: Some(milestone_alpha),
                title: String::from("Orch Parent"),
                description: String::new(),
                status: Some(TaskStatus::InProgress),
                track: Some(TaskTrack::Orchestrated),
                task_type: None,
            },
            None,
        )?
        .id;
    let orch_sub = store
        .create_task(
            &NewTask {
                project_id: project_id.clone(),
                parent_task_id: Some(orch_parent),
                milestone_id: Some(milestone_alpha),
                title: String::from("Orch Sub"),
                description: String::new(),
                status: None,
                track: None,
                task_type: None,
            },
            None,
        )?
        .id;
    let orch_other = store
        .create_task(
            &NewTask {
                project_id: project_id.clone(),
                parent_task_id: None,
                milestone_id: Some(milestone_beta),
                title: String::from("Orch Other"),
                description: String::new(),
                status: Some(TaskStatus::Ready),
                track: Some(TaskTrack::Orchestrated),
                task_type: None,
            },
            None,
        )?
        .id;
    let manual_task = store
        .create_task(
            &NewTask {
                project_id: project_id.clone(),
                parent_task_id: None,
                milestone_id: Some(milestone_alpha),
                title: String::from("Manual Task"),
                description: String::new(),
                status: Some(TaskStatus::InProgress),
                track: Some(TaskTrack::Manual),
                task_type: None,
            },
            None,
        )?
        .id;
    let other_project_task = store
        .create_task(
            &NewTask {
                project_id: other_project_id.clone(),
                parent_task_id: None,
                milestone_id: None,
                title: String::from("Foreign Task"),
                description: String::new(),
                status: Some(TaskStatus::InProgress),
                track: Some(TaskTrack::Orchestrated),
                task_type: None,
            },
            None,
        )?
        .id;
    Ok(FixtureTasks {
        orch_parent,
        orch_sub,
        orch_other,
        manual_task,
        other_project_task,
    })
}

fn setup_fixture(prefix: &str) -> Result<DraftFixture, DraftReadTestError> {
    let dir = TempDirGuard::new(prefix)?;
    let project_root = dir.path.join("project-main");
    let other_root = dir.path.join("project-other");
    fs::create_dir_all(&project_root)?;
    fs::create_dir_all(&other_root)?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);

    let project_id = ProjectId::new(Uuid::new_v4().to_string());
    let other_project_id = ProjectId::new(Uuid::new_v4().to_string());
    let main_project = store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("Main"),
        root_path: project_root.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(main_project.id, project_id);
    let other_project = store.create_project(&NewProject {
        id: other_project_id.clone(),
        name: String::from("Other"),
        root_path: other_root.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(other_project.id, other_project_id);

    let actor = BoardEventActor::user();
    let milestone_alpha = store
        .create_milestone(
            &NewMilestone {
                project_id: project_id.clone(),
                title: String::from("Milestone Alpha"),
                description: String::new(),
            },
            &actor,
        )?
        .id;
    let milestone_beta = store
        .create_milestone(
            &NewMilestone {
                project_id: project_id.clone(),
                title: String::from("Milestone Beta"),
                description: String::new(),
            },
            &actor,
        )?
        .id;
    let tasks = seed_fixture_tasks(
        &store,
        &project_id,
        &other_project_id,
        milestone_alpha,
        milestone_beta,
    )?;

    Ok(DraftFixture {
        dir,
        project_root,
        store,
        project_id,
        other_project_id,
        milestone_alpha,
        milestone_beta,
        orch_parent: tasks.orch_parent,
        orch_sub: tasks.orch_sub,
        orch_other: tasks.orch_other,
        manual_task: tasks.manual_task,
        other_project_task: tasks.other_project_task,
    })
}

fn create_local_draft(
    fx: &DraftFixture,
    target: DraftTarget,
    kind: DraftKind,
    title: &str,
    rel_path: &str,
    bytes: &[u8],
) -> Result<DraftId, DraftReadTestError> {
    let full = fx.project_root.join(rel_path);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&full, bytes)?;
    let input = NewBoardDraft::new(kind, title, rel_path, "PM")?;
    let created = fx
        .store
        .create_board_draft(target, &input, &BoardEventActor::user())?;
    Ok(created.id)
}

fn create_managed_draft(
    fx: &DraftFixture,
    spec: &ManagedDraftInput<'_>,
) -> Result<DraftId, DraftReadTestError> {
    let ext = Path::new(spec.display_path)
        .extension()
        .and_then(|value| value.to_str())
        .ok_or(DraftReadTestError::UnexpectedOutcome("missing extension"))?;
    let name = ManagedDraftName::generate(ext)?;
    let mut cursor = io::Cursor::new(spec.bytes);
    let mut guard =
        stream_reader_to_managed_draft(&fx.dir.path, spec.project_id, &name, &mut cursor)
            .map_err(|_| DraftReadTestError::UnexpectedOutcome("managed draft write failed"))?;
    let input = NewBoardDraft::new(spec.kind, spec.title, spec.display_path, "PM")?
        .with_stored_file(name.as_str())?;
    let created = fx
        .store
        .create_board_draft(spec.target, &input, &BoardEventActor::user())?;
    guard.disarm();
    Ok(created.id)
}

fn seed_draft_set(fx: &DraftFixture) -> Result<SeededDraftSet, DraftReadTestError> {
    let parent = create_local_draft(
        fx,
        DraftTarget::Task(fx.orch_parent),
        DraftKind::Design,
        "Parent Design",
        "drafts/parent.html",
        b"<h1>Parent</h1>",
    )?;
    let sub = create_local_draft(
        fx,
        DraftTarget::Task(fx.orch_sub),
        DraftKind::Design,
        "Sub Spec",
        "drafts/sub.md",
        b"# Sub",
    )?;
    let other_orch = create_local_draft(
        fx,
        DraftTarget::Task(fx.orch_other),
        DraftKind::Design,
        "Other Orch",
        "drafts/other.md",
        b"# Other",
    )?;
    let manual = create_local_draft(
        fx,
        DraftTarget::Task(fx.manual_task),
        DraftKind::Design,
        "Manual Design",
        "drafts/manual.html",
        b"<h1>Manual</h1>",
    )?;
    let alpha_milestone = create_local_draft(
        fx,
        DraftTarget::Milestone(fx.milestone_alpha),
        DraftKind::Design,
        "Milestone Alpha Plan",
        "drafts/ms-alpha.md",
        b"# MS Alpha",
    )?;
    let beta_milestone = create_local_draft(
        fx,
        DraftTarget::Milestone(fx.milestone_beta),
        DraftKind::Design,
        "Milestone Beta Plan",
        "drafts/ms-beta.md",
        b"# MS Beta",
    )?;
    let foreign = create_managed_draft(
        fx,
        &ManagedDraftInput {
            project_id: &fx.other_project_id,
            target: DraftTarget::Task(fx.other_project_task),
            kind: DraftKind::Design,
            title: "Foreign",
            display_path: "foreign.md",
            bytes: b"# Foreign",
        },
    )?;

    let approve = DraftDecision::new(DraftDecisionAction::Approve, "")?;
    let reject = DraftDecision::new(DraftDecisionAction::Reject, "Needs contrast")?;
    let approved_sub = fx.store.decide_board_draft(sub, &approve)?;
    assert_eq!(approved_sub.status, DraftStatus::Approved);
    let rejected_ms = fx.store.decide_board_draft(alpha_milestone, &reject)?;
    assert_eq!(rejected_ms.status, DraftStatus::Rejected);

    Ok(SeededDraftSet {
        parent,
        sub,
        other_orch,
        manual,
        alpha_milestone,
        beta_milestone,
        foreign,
    })
}

#[tokio::test]
async fn draft_read_tools_require_board_drafts_read_permission() -> Result<(), DraftReadTestError> {
    let fx = setup_fixture("beamshift-draft-perm")?;
    let draft_id = create_local_draft(
        &fx,
        DraftTarget::Task(fx.orch_parent),
        DraftKind::Design,
        "Spec",
        "docs/spec.md",
        b"# Spec\n",
    )?;

    for role in [
        McpRole::ProjectManager,
        McpRole::ManualSession,
        McpRole::OrchestratedAgent,
    ] {
        let actor = principal(&fx.project_id, role);
        let names: Vec<&str> = list_tools(&actor).into_iter().map(|def| def.name).collect();
        assert!(names.contains(&BoardTool::ListDrafts.as_str()));
        assert!(names.contains(&BoardTool::GetDraft.as_str()));
    }

    let mut stripped = principal(&fx.project_id, McpRole::ProjectManager);
    assert!(stripped.permissions.remove(&McpPermission::BoardDraftsRead));
    let stripped_names: Vec<&str> = list_tools(&stripped)
        .into_iter()
        .map(|def| def.name)
        .collect();
    assert!(!stripped_names.contains(&BoardTool::ListDrafts.as_str()));
    assert!(!stripped_names.contains(&BoardTool::GetDraft.as_str()));

    let list_denied = call_err_text(
        &fx.store,
        &fx.dir.path,
        &stripped,
        BoardTool::ListDrafts,
        json!({}),
    )
    .await?;
    assert!(list_denied.contains("Permission denied"));

    let get_denied = call_err_text(
        &fx.store,
        &fx.dir.path,
        &stripped,
        BoardTool::GetDraft,
        json!({ "draft_id": draft_id.as_i64() }),
    )
    .await?;
    assert!(get_denied.contains("Permission denied"));

    let direct_list = handle_list_drafts(&fx.store, &stripped, Some(json!({}))).await;
    assert!(matches!(
        direct_list,
        Err(ToolCallError::MissingPermission(
            McpPermission::BoardDraftsRead
        ))
    ));
    let renderer = super::test_draft_renderer(&fx.dir.path);
    let direct_get = handle_get_draft(
        &fx.store,
        &fx.dir.path,
        &renderer,
        &stripped,
        Some(json!({ "draft_id": draft_id.as_i64() })),
    )
    .await;
    assert!(matches!(
        direct_get,
        Err(ToolCallError::MissingPermission(
            McpPermission::BoardDraftsRead
        ))
    ));
    Ok(())
}

#[tokio::test]
async fn board_list_drafts_returns_full_metadata_and_validates_filters()
-> Result<(), DraftReadTestError> {
    let fx = setup_fixture("beamshift-draft-list-meta")?;
    let seeded = seed_draft_set(&fx)?;
    let pm = principal(&fx.project_id, McpRole::ProjectManager);

    let all: ListDraftsPayload = call_ok_json(
        &fx.store,
        &fx.dir.path,
        &pm,
        BoardTool::ListDrafts,
        json!({}),
    )
    .await?;
    let all_ids: Vec<i64> = all.drafts.iter().map(|draft| draft.id).collect();
    assert_eq!(
        all_ids,
        vec![
            seeded.beta_milestone.as_i64(),
            seeded.alpha_milestone.as_i64(),
            seeded.manual.as_i64(),
            seeded.other_orch.as_i64(),
            seeded.sub.as_i64(),
            seeded.parent.as_i64(),
        ]
    );
    assert!(!all_ids.contains(&seeded.foreign.as_i64()));

    let rejected_ms = all
        .drafts
        .iter()
        .find(|draft| draft.id == seeded.alpha_milestone.as_i64())
        .ok_or(DraftReadTestError::UnexpectedOutcome(
            "missing milestone draft",
        ))?;
    assert_eq!(rejected_ms.task_id, None);
    assert_eq!(rejected_ms.milestone_id, Some(fx.milestone_alpha.as_i64()));
    assert_eq!(rejected_ms.kind, "design");
    assert_eq!(rejected_ms.title, "Milestone Alpha Plan");
    assert_eq!(rejected_ms.file_path, "drafts/ms-alpha.md");
    assert_eq!(rejected_ms.author, "PM");
    assert_eq!(rejected_ms.status, "rejected");
    assert_eq!(rejected_ms.feedback, "Needs contrast");
    assert!(rejected_ms.created_at > 0);
    assert!(rejected_ms.updated_at >= rejected_ms.created_at);
    assert!(rejected_ms.decided_at.is_some());

    let approved_only: ListDraftsPayload = call_ok_json(
        &fx.store,
        &fx.dir.path,
        &pm,
        BoardTool::ListDrafts,
        json!({ "status": "approved" }),
    )
    .await?;
    assert_eq!(approved_only.drafts.len(), 1);
    assert_eq!(approved_only.drafts[0].id, seeded.sub.as_i64());

    let rejected_technical_filter = call_err_text(
        &fx.store,
        &fx.dir.path,
        &pm,
        BoardTool::ListDrafts,
        json!({ "kind": "technical" }),
    )
    .await?;
    assert!(rejected_technical_filter.contains("unknown field `kind`"));

    let by_task: ListDraftsPayload = call_ok_json(
        &fx.store,
        &fx.dir.path,
        &pm,
        BoardTool::ListDrafts,
        json!({ "task_id": fx.orch_parent.as_i64() }),
    )
    .await?;
    assert_eq!(by_task.drafts.len(), 1);
    assert_eq!(by_task.drafts[0].id, seeded.parent.as_i64());

    let by_milestone: ListDraftsPayload = call_ok_json(
        &fx.store,
        &fx.dir.path,
        &pm,
        BoardTool::ListDrafts,
        json!({ "milestone_id": fx.milestone_beta.as_i64() }),
    )
    .await?;
    assert_eq!(by_milestone.drafts.len(), 1);
    assert_eq!(by_milestone.drafts[0].id, seeded.beta_milestone.as_i64());

    for (args, expected) in [
        (
            json!({
                "task_id": fx.orch_parent.as_i64(),
                "milestone_id": fx.milestone_alpha.as_i64()
            }),
            "not both",
        ),
        (json!({ "status": "bogus" }), "Draft status must be one of"),
        (json!({ "kind": "bogus" }), "unknown field `kind`"),
        (
            json!({ "task_id": fx.other_project_task.as_i64() }),
            "Task not found",
        ),
    ] {
        let msg = call_err_text(&fx.store, &fx.dir.path, &pm, BoardTool::ListDrafts, args).await?;
        assert!(msg.contains(expected));
    }
    Ok(())
}

#[tokio::test]
async fn board_list_drafts_enforces_scope_track_and_project_isolation()
-> Result<(), DraftReadTestError> {
    let fx = setup_fixture("beamshift-draft-list-scope")?;
    let seeded = seed_draft_set(&fx)?;

    let scoped_sub_agent =
        principal(&fx.project_id, McpRole::OrchestratedAgent).with_scoped_task(fx.orch_sub);
    let scoped_list: ListDraftsPayload = call_ok_json(
        &fx.store,
        &fx.dir.path,
        &scoped_sub_agent,
        BoardTool::ListDrafts,
        json!({}),
    )
    .await?;
    let scoped_ids: Vec<i64> = scoped_list.drafts.iter().map(|draft| draft.id).collect();
    assert_eq!(
        scoped_ids,
        vec![
            seeded.alpha_milestone.as_i64(),
            seeded.sub.as_i64(),
            seeded.parent.as_i64(),
        ]
    );

    for (args, expected) in [
        (
            json!({ "task_id": fx.manual_task.as_i64() }),
            "Task not found",
        ),
        (
            json!({ "task_id": fx.orch_other.as_i64() }),
            "Task not found",
        ),
        (
            json!({ "milestone_id": fx.milestone_beta.as_i64() }),
            "Milestone not found",
        ),
    ] {
        let err = call_err_text(
            &fx.store,
            &fx.dir.path,
            &scoped_sub_agent,
            BoardTool::ListDrafts,
            args,
        )
        .await?;
        assert!(err.contains(expected));
    }

    let unscoped_orch = principal(&fx.project_id, McpRole::OrchestratedAgent);
    let unscoped_list: ListDraftsPayload = call_ok_json(
        &fx.store,
        &fx.dir.path,
        &unscoped_orch,
        BoardTool::ListDrafts,
        json!({}),
    )
    .await?;
    assert!(unscoped_list.drafts.is_empty());

    let mut manual_only_pm = principal(&fx.project_id, McpRole::ProjectManager);
    assert!(
        manual_only_pm
            .allowed_tracks
            .remove(&TaskTrack::Orchestrated)
    );
    let track_filtered: ListDraftsPayload = call_ok_json(
        &fx.store,
        &fx.dir.path,
        &manual_only_pm,
        BoardTool::ListDrafts,
        json!({}),
    )
    .await?;
    let track_ids: Vec<i64> = track_filtered.drafts.iter().map(|draft| draft.id).collect();
    assert_eq!(
        track_ids,
        vec![
            seeded.beta_milestone.as_i64(),
            seeded.alpha_milestone.as_i64(),
            seeded.manual.as_i64(),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn board_get_overview_reports_accurate_task_and_milestone_draft_counts()
-> Result<(), DraftReadTestError> {
    let fx = setup_fixture("beamshift-draft-overview")?;
    let d1 = create_local_draft(
        &fx,
        DraftTarget::Task(fx.orch_parent),
        DraftKind::Design,
        "D1",
        "d1.html",
        b"<p>1</p>",
    )?;
    let d2 = create_local_draft(
        &fx,
        DraftTarget::Task(fx.orch_parent),
        DraftKind::Design,
        "D2",
        "d2.md",
        b"# 2",
    )?;
    let d3 = create_local_draft(
        &fx,
        DraftTarget::Task(fx.manual_task),
        DraftKind::Design,
        "D3",
        "d3.html",
        b"<p>3</p>",
    )?;
    let m1 = create_local_draft(
        &fx,
        DraftTarget::Milestone(fx.milestone_alpha),
        DraftKind::Design,
        "M1",
        "m1.md",
        b"# M1",
    )?;
    assert!(d1.as_i64() < d2.as_i64() && d2.as_i64() < d3.as_i64() && d3.as_i64() < m1.as_i64());

    let pm = principal(&fx.project_id, McpRole::ProjectManager);
    let overview: OverviewWithDraftCountsPayload = call_ok_json(
        &fx.store,
        &fx.dir.path,
        &pm,
        BoardTool::GetOverview,
        json!({}),
    )
    .await?;

    let alpha_count = overview
        .milestones
        .iter()
        .find(|ms| ms.id == fx.milestone_alpha.as_i64())
        .map(|ms| ms.draft_count);
    let beta_count = overview
        .milestones
        .iter()
        .find(|ms| ms.id == fx.milestone_beta.as_i64())
        .map(|ms| ms.draft_count);
    assert_eq!(alpha_count, Some(1));
    assert_eq!(beta_count, Some(0));

    let parent_count = overview
        .tasks
        .iter()
        .find(|task| task.id == fx.orch_parent.as_i64())
        .map(|task| task.draft_count);
    let manual_count = overview
        .tasks
        .iter()
        .find(|task| task.id == fx.manual_task.as_i64())
        .map(|task| task.draft_count);
    let other_count = overview
        .tasks
        .iter()
        .find(|task| task.id == fx.orch_other.as_i64())
        .map(|task| task.draft_count);
    assert_eq!(parent_count, Some(2));
    assert_eq!(manual_count, Some(1));
    assert_eq!(other_count, Some(0));

    let scoped_other =
        principal(&fx.project_id, McpRole::OrchestratedAgent).with_scoped_task(fx.orch_other);
    let scoped_overview: OverviewWithDraftCountsPayload = call_ok_json(
        &fx.store,
        &fx.dir.path,
        &scoped_other,
        BoardTool::GetOverview,
        json!({}),
    )
    .await?;
    let scoped_alpha = scoped_overview
        .milestones
        .iter()
        .find(|ms| ms.id == fx.milestone_alpha.as_i64())
        .map(|ms| ms.draft_count);
    let scoped_parent = scoped_overview
        .tasks
        .iter()
        .find(|task| task.id == fx.orch_parent.as_i64())
        .map(|task| task.draft_count);
    assert_eq!(scoped_alpha, Some(0));
    assert_eq!(scoped_parent, Some(0));
    Ok(())
}

#[tokio::test]
async fn board_get_draft_paginates_utf8_across_multibyte_boundaries()
-> Result<(), DraftReadTestError> {
    let fx = setup_fixture("beamshift-draft-utf8")?;
    let utf8_body = "Alpha café → 🚀 beta γδζ end!";
    let managed_id = create_managed_draft(
        &fx,
        &ManagedDraftInput {
            project_id: &fx.project_id,
            target: DraftTarget::Task(fx.orch_parent),
            kind: DraftKind::Design,
            title: "Managed UTF-8",
            display_path: "notes/utf8.md",
            bytes: utf8_body.as_bytes(),
        },
    )?;

    let pm = principal(&fx.project_id, McpRole::ProjectManager);
    let mut stitched = String::new();
    let mut offset: u64 = 0;
    let mut pages = 0_usize;
    loop {
        let page: DraftTextPayload = call_ok_json(
            &fx.store,
            &fx.dir.path,
            &pm,
            BoardTool::GetDraft,
            json!({
                "draft_id": managed_id.as_i64(),
                "offset_bytes": offset,
                "max_bytes": 5
            }),
        )
        .await?;
        assert_eq!(page.id, managed_id.as_i64());
        assert_eq!(page.task_id, Some(fx.orch_parent.as_i64()));
        assert_eq!(page.milestone_id, None);
        assert_eq!(page.kind, "design");
        assert_eq!(page.title, "Managed UTF-8");
        assert_eq!(page.file_path, "notes/utf8.md");
        assert_eq!(page.media_type, "text/markdown");
        assert_eq!(page.size_bytes, u64::try_from(utf8_body.len())?);
        assert_eq!(page.offset_bytes, offset);
        assert!(page.content.len() <= 5 && !page.content.is_empty());
        stitched.push_str(&page.content);
        pages += 1;
        if let Some(next) = page.next_offset_bytes {
            assert!(page.truncated);
            assert_eq!(next, offset + u64::try_from(page.content.len())?);
            offset = next;
        } else {
            assert!(!page.truncated);
            break;
        }
    }
    assert!(pages > 4);
    assert_eq!(stitched, utf8_body);

    let body_len = u64::try_from(utf8_body.len())?;
    let at_eof: DraftTextPayload = call_ok_json(
        &fx.store,
        &fx.dir.path,
        &pm,
        BoardTool::GetDraft,
        json!({
            "draft_id": managed_id.as_i64(),
            "offset_bytes": body_len
        }),
    )
    .await?;
    assert_eq!(at_eof.content, "");
    assert!(!at_eof.truncated);
    assert_eq!(at_eof.next_offset_bytes, None);

    let past_eof_err = call_err_text(
        &fx.store,
        &fx.dir.path,
        &pm,
        BoardTool::GetDraft,
        json!({
            "draft_id": managed_id.as_i64(),
            "offset_bytes": body_len + 10
        }),
    )
    .await?;
    assert!(past_eof_err.contains("offset_bytes"));
    assert!(past_eof_err.contains("exceeds"));
    Ok(())
}

#[tokio::test]
async fn board_get_draft_rejects_bad_pagination_params_and_local_symlinks()
-> Result<(), DraftReadTestError> {
    let fx = setup_fixture("beamshift-draft-bounds")?;
    let utf8_body = "start 🚀 end";
    let managed_id = create_managed_draft(
        &fx,
        &ManagedDraftInput {
            project_id: &fx.project_id,
            target: DraftTarget::Task(fx.orch_parent),
            kind: DraftKind::Design,
            title: "Bounds UTF-8",
            display_path: "notes/bounds.md",
            bytes: utf8_body.as_bytes(),
        },
    )?;

    let pm = principal(&fx.project_id, McpRole::ProjectManager);
    let rocket_offset = u64::try_from(
        utf8_body
            .find('🚀')
            .ok_or(DraftReadTestError::UnexpectedOutcome("missing rocket"))?,
    )?;

    for (args, expected) in [
        (
            json!({ "draft_id": managed_id.as_i64(), "max_bytes": 0 }),
            "max_bytes",
        ),
        (
            json!({
                "draft_id": managed_id.as_i64(),
                "max_bytes": MAX_MCP_TEXT_BYTES + 1
            }),
            "max_bytes",
        ),
        (
            json!({ "draft_id": managed_id.as_i64(), "offset_bytes": rocket_offset + 1 }),
            "UTF-8 character boundary",
        ),
        (
            json!({
                "draft_id": managed_id.as_i64(),
                "offset_bytes": rocket_offset,
                "max_bytes": 2
            }),
            "too small",
        ),
    ] {
        let msg = call_err_text(&fx.store, &fx.dir.path, &pm, BoardTool::GetDraft, args).await?;
        assert!(msg.contains(expected));
    }

    let local_id = create_local_draft(
        &fx,
        DraftTarget::Milestone(fx.milestone_alpha),
        DraftKind::Design,
        "Legacy Local HTML",
        "legacy/page.html",
        b"<!doctype html><p>Hello</p>",
    )?;
    let local_page: DraftTextPayload = call_ok_json(
        &fx.store,
        &fx.dir.path,
        &pm,
        BoardTool::GetDraft,
        json!({ "draft_id": local_id.as_i64() }),
    )
    .await?;
    assert_eq!(local_page.media_type, "text/html");
    assert_eq!(local_page.content, "<!doctype html><p>Hello</p>");
    assert_eq!(local_page.milestone_id, Some(fx.milestone_alpha.as_i64()));

    let outside_secret = fx.dir.path.join("outside-secret.txt");
    fs::write(&outside_secret, b"TOP SECRET")?;
    symlink(&outside_secret, fx.project_root.join("legacy/link.txt"))?;
    let symlink_input =
        NewBoardDraft::new(DraftKind::Design, "Symlink Draft", "legacy/link.txt", "PM")?;
    let symlink_draft_id = fx
        .store
        .create_board_draft(
            DraftTarget::Task(fx.orch_parent),
            &symlink_input,
            &BoardEventActor::user(),
        )?
        .id;
    let symlink_err = call_err_text(
        &fx.store,
        &fx.dir.path,
        &pm,
        BoardTool::GetDraft,
        json!({ "draft_id": symlink_draft_id.as_i64() }),
    )
    .await?;
    assert!(symlink_err.contains("symbolic link"));
    Ok(())
}

#[tokio::test]
async fn board_get_draft_serves_svg_as_text_and_raster_as_inline_image()
-> Result<(), DraftReadTestError> {
    let fx = setup_fixture("beamshift-draft-inline")?;
    let svg_body = b"\x3csvg xmlns=\"http://www.w3.org/2000/svg\"\x3e\x3c/svg\x3e";
    let png_bytes = b"\x89PNG\r\n\x1a\ndraft-png-payload";
    let jpg_bytes = b"\xFF\xD8\xFF\xE0draft-jpg-payload";

    let svg_id = create_local_draft(
        &fx,
        DraftTarget::Task(fx.orch_parent),
        DraftKind::Design,
        "Diagram SVG",
        "media/diagram.svg",
        svg_body,
    )?;
    let png_id = create_local_draft(
        &fx,
        DraftTarget::Task(fx.orch_parent),
        DraftKind::Design,
        "Mockup PNG",
        "media/mockup.png",
        png_bytes,
    )?;
    let jpg_id = create_local_draft(
        &fx,
        DraftTarget::Task(fx.orch_parent),
        DraftKind::Design,
        "Photo JPG",
        "media/photo.jpg",
        jpg_bytes,
    )?;

    let pm = principal(&fx.project_id, McpRole::ProjectManager);

    let svg_result = invoke_tool(
        &fx.store,
        &fx.dir.path,
        &pm,
        BoardTool::GetDraft,
        json!({ "draft_id": svg_id.as_i64() }),
    )
    .await?;
    assert_eq!(svg_result.is_error, None);
    assert_eq!(svg_result.content.len(), 1);
    let Some(ToolContent::Text { text: svg_json }) = svg_result.content.into_iter().next() else {
        return Err(DraftReadTestError::UnexpectedOutcome("missing svg text"));
    };
    let svg_payload: DraftTextPayload = serde_json::from_str(&svg_json)?;
    assert_eq!(svg_payload.media_type, "image/svg+xml");
    assert_eq!(svg_payload.content, std::str::from_utf8(svg_body)?);

    for (draft_id, expected_mime, expected_bytes, expected_path) in [
        (
            png_id,
            "image/png",
            png_bytes.as_slice(),
            "media/mockup.png",
        ),
        (
            jpg_id,
            "image/jpeg",
            jpg_bytes.as_slice(),
            "media/photo.jpg",
        ),
    ] {
        let img_result = invoke_tool(
            &fx.store,
            &fx.dir.path,
            &pm,
            BoardTool::GetDraft,
            json!({ "draft_id": draft_id.as_i64() }),
        )
        .await?;
        assert_eq!(img_result.is_error, None);
        assert_eq!(img_result.content.len(), 2);
        let Some(ToolContent::Text { text: meta_json }) = img_result.content.first() else {
            return Err(DraftReadTestError::UnexpectedOutcome("missing image meta"));
        };
        let meta: DraftImageMetaPayload = serde_json::from_str(meta_json)?;
        assert_eq!(meta.id, draft_id.as_i64());
        assert_eq!(meta.file_path, expected_path);
        assert_eq!(meta.media_type, expected_mime);
        assert_eq!(meta.size_bytes, u64::try_from(expected_bytes.len())?);
        assert!(matches!(
            img_result.content.get(1),
            Some(ToolContent::Image { data, mime_type })
                if mime_type == expected_mime && *data == BASE64_STANDARD.encode(expected_bytes)
        ));
    }
    Ok(())
}

#[tokio::test]
async fn board_get_draft_returns_metadata_for_oversized_image_and_pdf()
-> Result<(), DraftReadTestError> {
    let fx = setup_fixture("beamshift-draft-binary")?;
    let pdf_bytes = b"%PDF-1.7\n1 0 obj\n";
    let pdf_id = create_local_draft(
        &fx,
        DraftTarget::Task(fx.orch_parent),
        DraftKind::Design,
        "Spec PDF",
        "media/spec.pdf",
        pdf_bytes,
    )?;

    let mut oversized_png = Vec::with_capacity(12 * 1024 * 1024);
    oversized_png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    oversized_png.resize(12 * 1024 * 1024, 0x42);
    let huge_png_id = create_local_draft(
        &fx,
        DraftTarget::Task(fx.orch_parent),
        DraftKind::Design,
        "Huge PNG",
        "media/huge.png",
        &oversized_png,
    )?;

    let pm = principal(&fx.project_id, McpRole::ProjectManager);
    let oversized_meta: DraftBinaryMetaPayload = call_ok_json(
        &fx.store,
        &fx.dir.path,
        &pm,
        BoardTool::GetDraft,
        json!({ "draft_id": huge_png_id.as_i64() }),
    )
    .await?;
    assert_eq!(oversized_meta.id, huge_png_id.as_i64());
    assert_eq!(oversized_meta.file_path, "media/huge.png");
    assert_eq!(oversized_meta.media_type, "image/png");
    assert_eq!(oversized_meta.size_bytes, 12 * 1024 * 1024);
    assert_eq!(oversized_meta.reason, "oversized");

    let pdf_meta: DraftBinaryMetaPayload = call_ok_json(
        &fx.store,
        &fx.dir.path,
        &pm,
        BoardTool::GetDraft,
        json!({ "draft_id": pdf_id.as_i64() }),
    )
    .await?;
    assert_eq!(pdf_meta.id, pdf_id.as_i64());
    assert_eq!(pdf_meta.file_path, "media/spec.pdf");
    assert_eq!(pdf_meta.media_type, "application/pdf");
    assert_eq!(pdf_meta.size_bytes, u64::try_from(pdf_bytes.len())?);
    assert_eq!(pdf_meta.reason, "binary_not_inlineable");
    Ok(())
}

#[tokio::test]
async fn board_get_draft_treats_later_page_invalid_utf8_and_nul_as_binary()
-> Result<(), DraftReadTestError> {
    let fx = setup_fixture("beamshift-draft-utf8-page2")?;
    let pm = principal(&fx.project_id, McpRole::ProjectManager);

    let invalid_page2_bytes = b"page1-valid\xFF\xFErest";
    let invalid_page2_id = create_local_draft(
        &fx,
        DraftTarget::Task(fx.orch_parent),
        DraftKind::Design,
        "Invalid Page 2",
        "edge/invalid-page2.txt",
        invalid_page2_bytes,
    )?;
    let first_page: DraftTextPayload = call_ok_json(
        &fx.store,
        &fx.dir.path,
        &pm,
        BoardTool::GetDraft,
        json!({
            "draft_id": invalid_page2_id.as_i64(),
            "offset_bytes": 0,
            "max_bytes": 11
        }),
    )
    .await?;
    assert_eq!(first_page.content, "page1-valid");
    assert!(first_page.truncated);
    assert_eq!(first_page.next_offset_bytes, Some(11));

    let second_page_meta: DraftBinaryMetaPayload = call_ok_json(
        &fx.store,
        &fx.dir.path,
        &pm,
        BoardTool::GetDraft,
        json!({
            "draft_id": invalid_page2_id.as_i64(),
            "offset_bytes": 11,
            "max_bytes": 11
        }),
    )
    .await?;
    assert_eq!(second_page_meta.reason, "binary_not_inlineable");

    let nul_offset = beamshift_contracts::DRAFT_SNIFF_HEADER_BYTES + 6;
    let mut nul_page2_bytes = vec![b'a'; nul_offset];
    nul_page2_bytes.extend_from_slice(b"\x00binary-tail");
    let nul_page2_id = create_local_draft(
        &fx,
        DraftTarget::Task(fx.orch_parent),
        DraftKind::Design,
        "NUL Page 2",
        "edge/nul-page2.txt",
        &nul_page2_bytes,
    )?;
    let nul_page1: DraftTextPayload = call_ok_json(
        &fx.store,
        &fx.dir.path,
        &pm,
        BoardTool::GetDraft,
        json!({
            "draft_id": nul_page2_id.as_i64(),
            "offset_bytes": 0,
            "max_bytes": nul_offset
        }),
    )
    .await?;
    assert_eq!(nul_page1.content.len(), nul_offset);
    assert!(nul_page1.truncated);
    assert_eq!(
        nul_page1.next_offset_bytes,
        Some(u64::try_from(nul_offset).unwrap_or(0))
    );

    let nul_page2_meta: DraftBinaryMetaPayload = call_ok_json(
        &fx.store,
        &fx.dir.path,
        &pm,
        BoardTool::GetDraft,
        json!({
            "draft_id": nul_page2_id.as_i64(),
            "offset_bytes": nul_offset,
            "max_bytes": 32
        }),
    )
    .await?;
    assert_eq!(nul_page2_meta.reason, "binary_not_inlineable");
    Ok(())
}

#[tokio::test]
async fn board_get_draft_treats_broken_lead_byte_and_truncated_eof_as_binary()
-> Result<(), DraftReadTestError> {
    let fx = setup_fixture("beamshift-draft-utf8-lead")?;
    let pm = principal(&fx.project_id, McpRole::ProjectManager);

    let broken_lead_id = create_local_draft(
        &fx,
        DraftTarget::Task(fx.orch_parent),
        DraftKind::Design,
        "Broken Lead",
        "edge/broken-lead.txt",
        b"\xC3\x28",
    )?;
    let broken_lead_meta: DraftBinaryMetaPayload = call_ok_json(
        &fx.store,
        &fx.dir.path,
        &pm,
        BoardTool::GetDraft,
        json!({
            "draft_id": broken_lead_id.as_i64(),
            "offset_bytes": 0,
            "max_bytes": 1
        }),
    )
    .await?;
    assert_eq!(broken_lead_meta.reason, "binary_not_inlineable");

    let truncated_eof_id = create_local_draft(
        &fx,
        DraftTarget::Task(fx.orch_parent),
        DraftKind::Design,
        "Truncated EOF",
        "edge/truncated-eof.txt",
        b"\xF0\x9F\x9A",
    )?;
    let truncated_eof_meta: DraftBinaryMetaPayload = call_ok_json(
        &fx.store,
        &fx.dir.path,
        &pm,
        BoardTool::GetDraft,
        json!({
            "draft_id": truncated_eof_id.as_i64(),
            "offset_bytes": 0,
            "max_bytes": 2
        }),
    )
    .await?;
    assert_eq!(truncated_eof_meta.reason, "binary_not_inlineable");
    Ok(())
}

#[tokio::test]
async fn board_get_draft_enforces_cross_project_and_orchestrated_scope_isolation()
-> Result<(), DraftReadTestError> {
    let fx = setup_fixture("beamshift-draft-scope")?;
    let seeded = seed_draft_set(&fx)?;

    let other_pm = principal(&fx.other_project_id, McpRole::ProjectManager);
    let cross_project = call_err_text(
        &fx.store,
        &fx.dir.path,
        &other_pm,
        BoardTool::GetDraft,
        json!({ "draft_id": seeded.parent.as_i64() }),
    )
    .await?;
    assert_eq!(cross_project, "Draft not found.");

    let scoped_parent =
        principal(&fx.project_id, McpRole::OrchestratedAgent).with_scoped_task(fx.orch_parent);
    for allowed_id in [seeded.sub, seeded.alpha_milestone] {
        let payload: DraftTextPayload = call_ok_json(
            &fx.store,
            &fx.dir.path,
            &scoped_parent,
            BoardTool::GetDraft,
            json!({ "draft_id": allowed_id.as_i64() }),
        )
        .await?;
        assert_eq!(payload.id, allowed_id.as_i64());
    }
    let parent_html_pagination = call_err_text(
        &fx.store,
        &fx.dir.path,
        &scoped_parent,
        BoardTool::GetDraft,
        json!({ "draft_id": seeded.parent.as_i64(), "offset_bytes": 0 }),
    )
    .await?;
    assert!(
        parent_html_pagination
            .contains("offset_bytes and max_bytes are not allowed for HTML drafts")
    );
    for blocked_id in [seeded.other_orch, seeded.manual, seeded.beta_milestone] {
        let blocked = call_err_text(
            &fx.store,
            &fx.dir.path,
            &scoped_parent,
            BoardTool::GetDraft,
            json!({ "draft_id": blocked_id.as_i64() }),
        )
        .await?;
        assert_eq!(blocked, "Draft not found.");
    }
    Ok(())
}

fn setup_pm_draft_workspace(fx: &DraftFixture) -> Result<McpPrincipal, DraftReadTestError> {
    use beamshift_core::ledger::LedgerStore;
    use beamshift_core::mcp_auth::McpSubject;

    use crate::manager_vm::workspace_dir_for;

    let conv = fx.store.create_conversation(&fx.project_id)?;
    let workspace = workspace_dir_for(&fx.dir.path, conv.id);
    fs::create_dir_all(workspace.join("drafts"))?;
    fs::write(workspace.join("drafts/v1.html"), "<h1>v1</h1>")?;
    fs::write(workspace.join("drafts/v2.html"), "<h1>v2</h1>")?;

    let mut pm = principal(&fx.project_id, McpRole::ProjectManager);
    pm.sub = McpSubject::ManagerConversation(conv.id);
    Ok(pm)
}

async fn attach_slugged_draft(
    fx: &DraftFixture,
    pm: &McpPrincipal,
    title: &str,
    file_path: &str,
    slug: &str,
) -> Result<DraftMetaPayload, DraftReadTestError> {
    call_ok_json(
        &fx.store,
        &fx.dir.path,
        pm,
        BoardTool::AttachDraft,
        json!({
            "task_id": fx.orch_parent.as_i64(),
            "kind": "design",
            "title": title,
            "file_path": file_path,
            "slug": slug
        }),
    )
    .await
}

async fn assert_superseded_draft_in_get_and_task(
    fx: &DraftFixture,
    pm: &McpPrincipal,
    v1_id: i64,
    v2_id: i64,
) -> Result<(), DraftReadTestError> {
    let fetched_v1: DraftTextPayload = call_ok_json(
        &fx.store,
        &fx.dir.path,
        pm,
        BoardTool::GetDraft,
        json!({ "draft_id": v1_id }),
    )
    .await?;
    assert_eq!(fetched_v1.slug.as_deref(), Some("layout-slot"));
    assert_eq!(fetched_v1.status, "superseded");
    assert_eq!(fetched_v1.stored_status, "waiting");
    assert_eq!(fetched_v1.superseded_by, Some(v2_id));
    assert_eq!(fetched_v1.content, "<h1>v1</h1>");

    let task_detail: Value = call_ok_json(
        &fx.store,
        &fx.dir.path,
        pm,
        BoardTool::GetTask,
        json!({ "task_id": fx.orch_parent.as_i64() }),
    )
    .await?;
    let task_drafts: Vec<DraftMetaPayload> = serde_json::from_value(
        task_detail
            .get("drafts")
            .cloned()
            .ok_or(DraftReadTestError::UnexpectedOutcome("missing task drafts"))?,
    )?;
    let task_v1 = task_drafts
        .iter()
        .find(|draft| draft.id == v1_id)
        .ok_or(DraftReadTestError::UnexpectedOutcome("missing v1 in task"))?;
    assert_eq!(task_v1.status, "superseded");
    assert_eq!(task_v1.stored_status, "waiting");
    assert_eq!(task_v1.superseded_by, Some(v2_id));
    Ok(())
}

#[tokio::test]
async fn mcp_draft_tools_support_slug_attachment_and_superseded_status_filtering()
-> Result<(), DraftReadTestError> {
    let fx = setup_fixture("beamshift-draft-slug-mcp")?;
    let pm = setup_pm_draft_workspace(&fx)?;

    let bad_slug = call_err_text(
        &fx.store,
        &fx.dir.path,
        &pm,
        BoardTool::AttachDraft,
        json!({
            "task_id": fx.orch_parent.as_i64(),
            "kind": "design",
            "title": "Bad slug",
            "file_path": "drafts/v1.html",
            "slug": "not_valid_slug"
        }),
    )
    .await?;
    assert!(bad_slug.contains("Draft slug must use lowercase ASCII"));

    let v1 = attach_slugged_draft(&fx, &pm, "Layout v1", "drafts/v1.html", "Layout-Slot").await?;
    let v2 = attach_slugged_draft(&fx, &pm, "Layout v2", "drafts/v2.html", "layout-slot").await?;
    assert_eq!(v1.slug.as_deref(), Some("layout-slot"));
    assert_eq!(v1.status, "waiting");
    assert_eq!(v1.superseded_by, None);
    assert_eq!(v2.slug.as_deref(), Some("layout-slot"));
    assert_eq!(v2.status, "waiting");
    assert_eq!(v2.superseded_by, None);

    let waiting: ListDraftsPayload = call_ok_json(
        &fx.store,
        &fx.dir.path,
        &pm,
        BoardTool::ListDrafts,
        json!({ "task_id": fx.orch_parent.as_i64(), "status": "waiting" }),
    )
    .await?;
    assert_eq!(
        waiting.drafts.iter().map(|d| d.id).collect::<Vec<_>>(),
        vec![v2.id]
    );

    let superseded: ListDraftsPayload = call_ok_json(
        &fx.store,
        &fx.dir.path,
        &pm,
        BoardTool::ListDrafts,
        json!({ "task_id": fx.orch_parent.as_i64(), "status": "superseded" }),
    )
    .await?;
    assert_eq!(superseded.drafts.len(), 1);
    assert_eq!(superseded.drafts[0].id, v1.id);
    assert_eq!(superseded.drafts[0].slug.as_deref(), Some("layout-slot"));
    assert_eq!(superseded.drafts[0].status, "superseded");
    assert_eq!(superseded.drafts[0].stored_status, "waiting");
    assert_eq!(superseded.drafts[0].superseded_by, Some(v2.id));

    assert_superseded_draft_in_get_and_task(&fx, &pm, v1.id, v2.id).await
}
