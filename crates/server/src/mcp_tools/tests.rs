// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;

use beamshift_core::board::{BoardStore, NewTask, TaskPatch, TaskStatus, TaskTrack};
use beamshift_core::board_draft::{BoardDraftRejection, DraftKind, DraftStatus};
use beamshift_core::ledger::ConversationId;
use beamshift_core::mcp_auth::{McpPermission, McpPrincipal, McpRole, McpSubject};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::terminal::TabId;
use beamshift_store::{SqliteStore, StoreError, TaskWriteRefusal};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::draft_storage::open_managed_draft_file;
use crate::manager_vm::workspace_dir_for;

use super::attach_draft::{DraftFileError, handle_attach_draft};
use super::types::{CallToolResult, ToolContent};
use super::{
    BoardTool, ToolCallError, ToolInvocation, call_tool, handle_create_task, handle_get_overview,
    handle_get_task, handle_move_task_status, handle_update_task, list_tools,
};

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
                "failed to clean up mcp_tools test temp directory"
            );
        }
    }
}

#[derive(Deserialize)]
struct TaskPayload {
    id: i64,
    status: String,
    stored_status: Option<String>,
    paused_by_parent: bool,
}

#[derive(Deserialize)]
struct SubtaskPayload {
    id: i64,
    status: String,
    stored_status: Option<String>,
    paused_by_parent: bool,
}

#[derive(Deserialize)]
struct TaskDetailPayload {
    status: String,
    stored_status: Option<String>,
    paused_by_parent: bool,
    subtasks: Vec<SubtaskPayload>,
}

#[derive(Deserialize)]
struct OverviewPayload {
    tasks: Vec<TaskPayload>,
}

#[derive(Deserialize)]
struct MoveStatusSchema {
    properties: MoveStatusProperties,
}

#[derive(Deserialize)]
struct MoveStatusProperties {
    status: StatusEnumProperty,
}

#[derive(Deserialize)]
struct StatusEnumProperty {
    #[serde(rename = "enum")]
    allowed: Vec<String>,
}

#[derive(Deserialize)]
struct DraftPayload {
    id: i64,
    task_id: Option<i64>,
    kind: String,
    title: String,
    file_path: String,
    status: String,
}

fn decode_ok_json<T: serde::de::DeserializeOwned>(
    result: CallToolResult,
) -> Result<T, Box<dyn Error>> {
    assert_ne!(result.is_error, Some(true));
    let Some(ToolContent::Text { text }) = result.content.into_iter().next() else {
        return Err("missing text content".into());
    };
    Ok(serde_json::from_str(&text)?)
}

fn principal(project_id: &ProjectId, role: McpRole) -> McpPrincipal {
    McpPrincipal::for_role(
        String::from("jti-test"),
        McpSubject::ManagerConversation(ConversationId::new(1)),
        project_id.clone(),
        role,
        String::from("Test Agent"),
    )
}

fn setup_store(
    prefix: &str,
) -> Result<(TempDirGuard, Arc<SqliteStore>, ProjectId), Box<dyn Error>> {
    let dir = TempDirGuard::new(prefix)?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let project_id = ProjectId::new("proj-mcp");
    let created = store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("MCP Project"),
        root_path: dir.path.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(created.id, project_id);
    Ok((dir, store, project_id))
}

async fn mcp_move(
    store: &Arc<SqliteStore>,
    actor: &McpPrincipal,
    task_id: i64,
    status: &str,
) -> Result<TaskPayload, Box<dyn Error>> {
    let result = handle_move_task_status(
        store,
        actor,
        Some(json!({ "task_id": task_id, "status": status })),
    )
    .await
    .map_err(|err| err.to_string())?;
    decode_ok_json(result)
}

#[tokio::test]
async fn project_manager_can_mark_subtask_done_but_not_top_level_task() -> Result<(), Box<dyn Error>>
{
    let (dir, store, project_id) = setup_store("beamshift-mcp-pm")?;
    assert!(dir.path.is_dir());
    let pm = principal(&project_id, McpRole::ProjectManager);
    let manual = principal(&project_id, McpRole::ManualSession);

    let parent = store.create_task(&NewTask {
        project_id: project_id.clone(),
        parent_task_id: None,
        milestone_id: None,
        title: String::from("Parent"),
        description: String::new(),
        status: Some(TaskStatus::InProgress),
        track: TaskTrack::Manual,
    })?;

    let created: TaskPayload = decode_ok_json(
        handle_create_task(
            &store,
            &pm,
            Some(json!({ "title": "Subtask 1", "parent_task_id": parent.id.as_i64() })),
        )
        .await
        .map_err(|err| err.to_string())?,
    )?;
    assert_eq!(created.status, "ready");
    assert_eq!(created.stored_status, None);
    assert!(!created.paused_by_parent);

    let orchestrated = principal(&project_id, McpRole::OrchestratedAgent);
    let active = mcp_move(&store, &manual, created.id, "in_progress").await?;
    assert_eq!(active.stored_status.as_deref(), Some("in_progress"));
    assert_eq!(
        mcp_move(&store, &manual, created.id, "in_review")
            .await?
            .status,
        "in_review"
    );
    assert!(
        mcp_move(&store, &orchestrated, created.id, "done")
            .await
            .is_err()
    );

    let manual_done = mcp_move(&store, &manual, created.id, "done").await?;
    assert_eq!(manual_done.status, "done");
    assert_eq!(manual_done.stored_status.as_deref(), Some("done"));

    let manual_reopened = mcp_move(&store, &manual, created.id, "ready").await?;
    assert_eq!(manual_reopened.status, "ready");
    assert_eq!(manual_reopened.stored_status, None);

    let pm_done = mcp_move(&store, &pm, created.id, "done").await?;
    assert_eq!(pm_done.status, "done");
    assert_eq!(pm_done.stored_status.as_deref(), Some("done"));

    let reopened = mcp_move(&store, &pm, created.id, "ready").await?;
    assert_eq!(reopened.status, "ready");
    assert_eq!(reopened.stored_status, None);

    assert!(
        mcp_move(&store, &pm, parent.id.as_i64(), "in_review")
            .await
            .is_err()
    );
    let redone = mcp_move(&store, &pm, created.id, "done").await?;
    assert_eq!(redone.status, "done");
    assert!(
        mcp_move(&store, &pm, parent.id.as_i64(), "done")
            .await
            .is_err()
    );
    assert!(
        handle_update_task(
            &store,
            &pm,
            Some(json!({ "task_id": created.id, "parent_task_id": null, "status": "done" })),
        )
        .await
        .is_err()
    );
    assert_eq!(
        mcp_move(&store, &pm, parent.id.as_i64(), "in_review")
            .await?
            .status,
        "in_review"
    );

    Ok(())
}

#[tokio::test]
async fn orchestrated_agent_and_paused_subtasks_enforce_effective_status()
-> Result<(), Box<dyn Error>> {
    let (dir, store, project_id) = setup_store("beamshift-mcp-orch")?;
    assert!(dir.path.is_dir());
    let orch = principal(&project_id, McpRole::OrchestratedAgent);
    let pm = principal(&project_id, McpRole::ProjectManager);

    let parent = store.create_task(&NewTask {
        project_id: project_id.clone(),
        parent_task_id: None,
        milestone_id: None,
        title: String::from("Orch Parent"),
        description: String::new(),
        status: Some(TaskStatus::InProgress),
        track: TaskTrack::Orchestrated,
    })?;
    let sub = store.create_task(&NewTask {
        project_id: project_id.clone(),
        parent_task_id: Some(parent.id),
        milestone_id: None,
        title: String::from("Orch Sub"),
        description: String::new(),
        status: None,
        track: TaskTrack::Orchestrated,
    })?;

    let started = mcp_move(&store, &orch, sub.id.as_i64(), "in_progress").await?;
    assert_eq!(started.status, "in_progress");
    assert_eq!(started.stored_status.as_deref(), Some("in_progress"));
    assert!(
        mcp_move(&store, &orch, sub.id.as_i64(), "done")
            .await
            .is_err()
    );

    let shelved = store.update_task(
        parent.id,
        &TaskPatch {
            status: Some(TaskStatus::Recorded),
            ..TaskPatch::default()
        },
        None,
    )?;
    assert_eq!(shelved.status, TaskStatus::Recorded);

    assert!(
        mcp_move(&store, &orch, sub.id.as_i64(), "in_review")
            .await
            .is_err()
    );
    assert!(
        mcp_move(&store, &pm, sub.id.as_i64(), "done")
            .await
            .is_err()
    );

    let detail: TaskDetailPayload = decode_ok_json(
        handle_get_task(&store, &pm, Some(json!({ "task_id": parent.id.as_i64() })))
            .await
            .map_err(|err| err.to_string())?,
    )?;
    assert_eq!(detail.status, "recorded");
    assert_eq!(detail.stored_status.as_deref(), Some("recorded"));
    assert!(!detail.paused_by_parent);
    assert_eq!(detail.subtasks.len(), 1);
    assert_eq!(detail.subtasks[0].id, sub.id.as_i64());
    assert_eq!(detail.subtasks[0].status, "recorded");
    assert_eq!(
        detail.subtasks[0].stored_status.as_deref(),
        Some("in_progress")
    );
    assert!(detail.subtasks[0].paused_by_parent);

    let overview: OverviewPayload = decode_ok_json(
        handle_get_overview(&store, &pm, Some(json!({ "status": "recorded" })))
            .await
            .map_err(|err| err.to_string())?,
    )?;
    assert_eq!(overview.tasks.len(), 2);

    Ok(())
}

#[test]
fn move_task_status_schema_exposes_done_for_project_manager_and_manual_sessions()
-> Result<(), Box<dyn Error>> {
    let project_id = ProjectId::new("proj-schema");

    for (role, expects_done) in [
        (McpRole::ProjectManager, true),
        (McpRole::ManualSession, true),
        (McpRole::OrchestratedAgent, false),
    ] {
        let tools = list_tools(&principal(&project_id, role));
        let move_tool = tools
            .iter()
            .find(|tool| tool.name == "board_move_task_status")
            .ok_or("missing board_move_task_status tool")?;
        let schema: MoveStatusSchema = serde_json::from_value(move_tool.input_schema.clone())?;
        assert_eq!(
            schema
                .properties
                .status
                .allowed
                .iter()
                .any(|status| status == "done"),
            expects_done
        );
    }

    Ok(())
}

#[tokio::test]
async fn status_free_promote_of_done_and_paused_subtasks_is_rejected() -> Result<(), Box<dyn Error>>
{
    let (dir, store, project_id) = setup_store("beamshift-mcp-promote-guard")?;
    assert!(dir.path.is_dir());
    let pm = principal(&project_id, McpRole::ProjectManager);
    let manual = principal(&project_id, McpRole::ManualSession);

    let parent = store.create_task(&NewTask {
        project_id: project_id.clone(),
        parent_task_id: None,
        milestone_id: None,
        title: String::from("Active Parent"),
        description: String::new(),
        status: Some(TaskStatus::InProgress),
        track: TaskTrack::Manual,
    })?;
    let sub = store.create_task(&NewTask {
        project_id: project_id.clone(),
        parent_task_id: Some(parent.id),
        milestone_id: None,
        title: String::from("Subtask"),
        description: String::new(),
        status: None,
        track: TaskTrack::Manual,
    })?;
    let done_sub = mcp_move(&store, &pm, sub.id.as_i64(), "done").await?;
    assert_eq!(done_sub.status, "done");

    let promote_args = json!({ "task_id": sub.id.as_i64(), "parent_task_id": null });
    let pm_promote_done = handle_update_task(&store, &pm, Some(promote_args.clone())).await;
    assert!(matches!(
        pm_promote_done,
        Err(ToolCallError::Store(StoreError::TaskWriteRefused(
            TaskWriteRefusal::StatusTransitionNotAllowed {
                from: TaskStatus::Done,
                to: TaskStatus::Done,
                ..
            }
        )))
    ));

    let manual_promote_done = handle_update_task(&store, &manual, Some(promote_args.clone())).await;
    assert!(matches!(
        manual_promote_done,
        Err(ToolCallError::Store(StoreError::TaskWriteRefused(
            TaskWriteRefusal::StatusTransitionNotAllowed {
                from: TaskStatus::Done,
                to: TaskStatus::Done,
                ..
            }
        )))
    ));

    let shelved_parent = store.update_task(
        parent.id,
        &TaskPatch {
            status: Some(TaskStatus::Recorded),
            ..TaskPatch::default()
        },
        None,
    )?;
    assert_eq!(shelved_parent.status, TaskStatus::Recorded);

    let promote_paused = handle_update_task(&store, &pm, Some(promote_args)).await;
    assert!(matches!(
        promote_paused,
        Err(ToolCallError::Store(StoreError::TaskWriteRefused(
            TaskWriteRefusal::StatusNotAllowed {
                status: TaskStatus::Recorded,
                ..
            }
        )))
    ));

    Ok(())
}

#[tokio::test]
async fn two_step_demote_done_then_promote_bypass_is_rejected() -> Result<(), Box<dyn Error>> {
    let (dir, store, project_id) = setup_store("beamshift-mcp-two-step")?;
    assert!(dir.path.is_dir());
    let pm = principal(&project_id, McpRole::ProjectManager);

    let parent = store.create_task(&NewTask {
        project_id: project_id.clone(),
        parent_task_id: None,
        milestone_id: None,
        title: String::from("Active Parent"),
        description: String::new(),
        status: Some(TaskStatus::InProgress),
        track: TaskTrack::Manual,
    })?;
    let top_in_review = store.create_task(&NewTask {
        project_id: project_id.clone(),
        parent_task_id: None,
        milestone_id: None,
        title: String::from("Top In Review"),
        description: String::new(),
        status: Some(TaskStatus::InReview),
        track: TaskTrack::Manual,
    })?;
    let demoted: TaskPayload = decode_ok_json(
        handle_update_task(
            &store,
            &pm,
            Some(json!({
                "task_id": top_in_review.id.as_i64(),
                "parent_task_id": parent.id.as_i64(),
                "status": "done"
            })),
        )
        .await
        .map_err(|err| err.to_string())?,
    )?;
    assert_eq!(demoted.status, "done");

    let two_step_promote = handle_update_task(
        &store,
        &pm,
        Some(json!({
            "task_id": top_in_review.id.as_i64(),
            "parent_task_id": null
        })),
    )
    .await;
    assert!(matches!(
        two_step_promote,
        Err(ToolCallError::Store(StoreError::TaskWriteRefused(
            TaskWriteRefusal::StatusTransitionNotAllowed {
                from: TaskStatus::Done,
                to: TaskStatus::Done,
                ..
            }
        )))
    ));

    Ok(())
}

#[tokio::test]
async fn create_subtask_enforces_create_status_permission() -> Result<(), Box<dyn Error>> {
    let (dir, store, project_id) = setup_store("beamshift-mcp-sub-create")?;
    assert!(dir.path.is_dir());
    let pm = principal(&project_id, McpRole::ProjectManager);

    let parent = store.create_task(&NewTask {
        project_id: project_id.clone(),
        parent_task_id: None,
        milestone_id: None,
        title: String::from("Parent"),
        description: String::new(),
        status: Some(TaskStatus::InProgress),
        track: TaskTrack::Manual,
    })?;

    for bad_status in ["ready", "in_progress", "done"] {
        let outcome = handle_create_task(
            &store,
            &pm,
            Some(json!({
                "title": "Bad Sub",
                "parent_task_id": parent.id.as_i64(),
                "status": bad_status
            })),
        )
        .await;
        assert!(matches!(
            outcome,
            Err(ToolCallError::CreateStatusNotAllowed(_))
        ));
    }

    let ok_sub: TaskPayload = decode_ok_json(
        handle_create_task(
            &store,
            &pm,
            Some(json!({
                "title": "Recorded Sub",
                "parent_task_id": parent.id.as_i64(),
                "status": "recorded"
            })),
        )
        .await
        .map_err(|err| err.to_string())?,
    )?;
    assert_eq!(ok_sub.status, "ready");
    assert_eq!(ok_sub.stored_status, None);

    Ok(())
}

#[test]
fn attach_draft_tool_is_visible_only_to_project_manager() {
    let project_id = ProjectId::new("proj-draft-visibility");

    for (role, expects_attach_draft) in [
        (McpRole::ProjectManager, true),
        (McpRole::ManualSession, false),
        (McpRole::OrchestratedAgent, false),
    ] {
        let actor = principal(&project_id, role);
        assert_eq!(
            BoardTool::AttachDraft.is_visible_to(&actor),
            expects_attach_draft
        );
        let tools = list_tools(&actor);
        assert_eq!(
            tools.iter().any(|tool| tool.name == "board_attach_draft"),
            expects_attach_draft
        );
    }
}

#[tokio::test]
async fn attach_draft_rejects_manual_session_and_non_manager_subjects() -> Result<(), String> {
    let (dir, store, project_id) =
        setup_store("beamshift-mcp-draft-deny").map_err(|err| err.to_string())?;
    let task = store
        .create_task(&NewTask {
            project_id: project_id.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Design task"),
            description: String::new(),
            status: Some(TaskStatus::InProgress),
            track: TaskTrack::Manual,
        })
        .map_err(|err| err.to_string())?;

    let args = json!({
        "task_id": task.id.as_i64(),
        "kind": "design",
        "title": "Draft",
        "file_path": "draft.html"
    });

    let manual = McpPrincipal::for_role(
        String::from("jti-manual"),
        McpSubject::Tab(TabId::new("tab-1")),
        project_id.clone(),
        McpRole::ManualSession,
        String::from("Manual Agent"),
    );

    let invocation = call_tool(
        &store,
        &dir.path,
        &manual,
        "board_attach_draft",
        Some(args.clone()),
    )
    .await;
    let ToolInvocation::Result(tool_result) = invocation else {
        return Err(String::from("expected ToolInvocation::Result"));
    };
    assert_eq!(tool_result.is_error, Some(true));
    let Some(ToolContent::Text { text }) = tool_result.content.into_iter().next() else {
        return Err(String::from("missing error text"));
    };
    assert_eq!(
        text,
        "Permission denied: tool 'board_attach_draft' is not available for your session."
    );

    let direct_manual = handle_attach_draft(&store, &dir.path, &manual, Some(args.clone())).await;
    assert!(matches!(
        direct_manual,
        Err(ToolCallError::MissingPermission(
            McpPermission::BoardDraftsWrite
        ))
    ));

    for subject in [
        McpSubject::Tab(TabId::new("tab-2")),
        McpSubject::Vm(String::from("vm-1")),
    ] {
        let non_manager_subject = McpPrincipal::for_role(
            String::from("jti-non-mgr"),
            subject,
            project_id.clone(),
            McpRole::ProjectManager,
            String::from("Non Manager Subject"),
        );
        assert!(
            !list_tools(&non_manager_subject)
                .iter()
                .any(|tool| tool.name == "board_attach_draft")
        );
        let outcome =
            handle_attach_draft(&store, &dir.path, &non_manager_subject, Some(args.clone())).await;
        assert!(matches!(
            outcome,
            Err(ToolCallError::DraftRequiresManagerSession)
        ));
    }

    Ok(())
}

#[tokio::test]
async fn project_manager_attaches_draft_from_manager_workspace() -> Result<(), String> {
    let (dir, store, project_id) =
        setup_store("beamshift-mcp-draft-pm").map_err(|err| err.to_string())?;
    let conv_id = ConversationId::new(42);
    let pm = McpPrincipal::for_role(
        String::from("jti-pm"),
        McpSubject::ManagerConversation(conv_id),
        project_id.clone(),
        McpRole::ProjectManager,
        String::from("Project Manager"),
    );

    let task = store
        .create_task(&NewTask {
            project_id: project_id.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Landing page"),
            description: String::new(),
            status: Some(TaskStatus::InProgress),
            track: TaskTrack::Manual,
        })
        .map_err(|err| err.to_string())?;

    let workspace = workspace_dir_for(&dir.path, conv_id);
    let draft_source = workspace.join("design/landing.html");
    if let Some(parent) = draft_source.parent() {
        fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    let expected_body = "<h1>Landing Draft</h1>";
    fs::write(&draft_source, expected_body).map_err(|err| err.to_string())?;

    let invocation = call_tool(
        &store,
        &dir.path,
        &pm,
        "board_attach_draft",
        Some(json!({
            "task_id": task.id.as_i64(),
            "kind": "design",
            "title": "Landing layout",
            "file_path": "design/landing.html"
        })),
    )
    .await;
    let ToolInvocation::Result(tool_result) = invocation else {
        return Err(String::from("expected ToolInvocation::Result"));
    };
    let created: DraftPayload = decode_ok_json(tool_result).map_err(|err| err.to_string())?;
    assert_eq!(created.task_id, Some(task.id.as_i64()));
    assert_eq!(created.kind, DraftKind::Design.as_str());
    assert_eq!(created.title, "Landing layout");
    assert_eq!(created.file_path, "design/landing.html");
    assert_eq!(created.status, DraftStatus::Waiting.as_str());

    let board = store
        .load_board(&project_id)
        .map_err(|err| err.to_string())?;
    let stored = board
        .drafts
        .iter()
        .find(|draft| draft.id.as_i64() == created.id)
        .ok_or_else(|| String::from("missing stored draft in board"))?;
    let stored_name = stored
        .stored_file
        .as_deref()
        .ok_or_else(|| String::from("missing managed draft filename"))?;
    let (mut file, meta, rel_path) = open_managed_draft_file(&dir.path, &project_id, stored_name)
        .map_err(|(_, msg)| msg.to_owned())?;
    assert_eq!(
        meta.len(),
        u64::try_from(expected_body.len()).map_err(|err| err.to_string())?
    );
    assert_eq!(rel_path, PathBuf::from(stored_name));
    let mut actual_body = String::new();
    let bytes_read = file
        .read_to_string(&mut actual_body)
        .map_err(|err| err.to_string())?;
    assert_eq!(bytes_read, expected_body.len());
    assert_eq!(actual_body, expected_body);

    let abs_ok = handle_attach_draft(
        &store,
        &dir.path,
        &pm,
        Some(json!({
            "task_id": task.id.as_i64(),
            "kind": "technical",
            "title": "Absolute in workspace",
            "file_path": draft_source.to_string_lossy()
        })),
    )
    .await;
    assert!(abs_ok.is_ok());

    Ok(())
}

fn attach_draft_args(task_id: i64, kind: &str, title: &str, file_path: &str) -> serde_json::Value {
    json!({
        "task_id": task_id,
        "kind": kind,
        "title": title,
        "file_path": file_path,
    })
}

#[tokio::test]
async fn project_manager_draft_confinement_rejects_missing_escape_and_symlink() -> Result<(), String>
{
    let (dir, store, project_id) =
        setup_store("beamshift-mcp-draft-confine").map_err(|err| err.to_string())?;
    let conv_id = ConversationId::new(42);
    let other_conv_id = ConversationId::new(99);
    let pm = McpPrincipal::for_role(
        String::from("jti-pm"),
        McpSubject::ManagerConversation(conv_id),
        project_id.clone(),
        McpRole::ProjectManager,
        String::from("Project Manager"),
    );

    let task = store
        .create_task(&NewTask {
            project_id: project_id.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Confinement task"),
            description: String::new(),
            status: Some(TaskStatus::InProgress),
            track: TaskTrack::Manual,
        })
        .map_err(|err| err.to_string())?;
    let task_id = task.id.as_i64();

    let workspace = workspace_dir_for(&dir.path, conv_id);
    for file_path in [
        String::from("design/landing.html"),
        workspace
            .join("design/landing.html")
            .to_string_lossy()
            .into_owned(),
    ] {
        let args = attach_draft_args(task_id, "design", "Missing workspace", &file_path);
        let missing = handle_attach_draft(&store, &dir.path, &pm, Some(args)).await;
        assert!(matches!(
            missing,
            Err(ToolCallError::DraftFile(
                DraftFileError::WorkspaceUnavailable
            ))
        ));
    }

    let draft_source = workspace.join("design/landing.html");
    if let Some(parent) = draft_source.parent() {
        fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    fs::write(&draft_source, "<h1>Draft</h1>").map_err(|err| err.to_string())?;

    let other_workspace = workspace_dir_for(&dir.path, other_conv_id);
    fs::create_dir_all(&other_workspace).map_err(|err| err.to_string())?;
    let other_draft = other_workspace.join("secret.html");
    fs::write(&other_draft, "<p>other</p>").map_err(|err| err.to_string())?;
    let cross_args = attach_draft_args(
        task_id,
        "design",
        "Cross conversation escape",
        &other_draft.to_string_lossy(),
    );
    let cross_conv = handle_attach_draft(&store, &dir.path, &pm, Some(cross_args)).await;
    assert!(matches!(
        cross_conv,
        Err(ToolCallError::DraftFile(DraftFileError::OutsideWorkspace))
    ));

    let dotdot_args = attach_draft_args(task_id, "design", "Dotdot escape", "../secret.html");
    let dotdot = handle_attach_draft(&store, &dir.path, &pm, Some(dotdot_args)).await;
    assert!(matches!(
        dotdot,
        Err(ToolCallError::Draft(
            BoardDraftRejection::FilePathHasUnsafeSegment
        ))
    ));

    let link_path = workspace.join("design/link.html");
    std::os::unix::fs::symlink(&draft_source, &link_path).map_err(|err| err.to_string())?;
    let link_args = attach_draft_args(task_id, "design", "Symlink draft", "design/link.html");
    let symlink_outcome = handle_attach_draft(&store, &dir.path, &pm, Some(link_args)).await;
    assert!(matches!(
        symlink_outcome,
        Err(ToolCallError::DraftFile(DraftFileError::Symlink))
    ));

    Ok(())
}
