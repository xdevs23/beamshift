// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;
use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use beamshift_core::attachment::StoredAttachment;
use beamshift_core::board::{
    BoardAuthor, BoardStore, NewTask, NewTaskRelation, TaskId, TaskPatch, TaskRelationKind,
    TaskStatus, TaskTrack,
};
use beamshift_core::board_comment::{CommentAttachmentId, NewTaskComment};
use beamshift_core::board_draft::{BoardDraftRejection, DraftKind, DraftStatus};
use beamshift_core::board_event::BoardEventActor;
use beamshift_core::ledger::{ConversationId, LedgerStore};
use beamshift_core::mcp_auth::{McpPermission, McpPrincipal, McpRole, McpSubject};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::terminal::TabId;
use beamshift_store::{BoardTransitionError, SqliteStore, StoreError, TaskWriteRefusal};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::draft_storage::{OpenManagedDraftError, open_managed_draft_file};
use crate::manager_vm::workspace_dir_for;

use super::attach_draft::{DraftFileError, handle_attach_draft};
use super::get_attachment::handle_get_attachment;
use super::types::{CallToolResult, ToolContent};
use super::{
    BoardTool, McpToolContext, ToolCallError, ToolInvocation, call_tool, handle_create_task,
    handle_get_changes, handle_get_overview, handle_get_task, handle_move_task_status,
    handle_update_task, list_tools,
};
use crate::bus::ChangeHub;
use crate::subagent_manager::test_support::TestSubagentRuntime;

async fn call_tool_with_test_ctx(
    store: &Arc<SqliteStore>,
    data_dir: &std::path::Path,
    actor: &McpPrincipal,
    name: &str,
    arguments: Option<serde_json::Value>,
) -> ToolInvocation {
    let (bus, tabs_signal) = ChangeHub::new();
    drop(tabs_signal);
    let bus = Arc::new(bus);
    let runtime =
        match TestSubagentRuntime::new_with_store(data_dir, Arc::clone(store), Arc::clone(&bus))
            .await
        {
            Ok(runtime) => runtime,
            Err(err) => return ToolInvocation::Result(CallToolResult::error(err.to_string())),
        };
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
    let result = call_tool(&ctx, actor, name, arguments).await;
    runtime.shutdown().await;
    result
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
    track: String,
    parent_task_id: Option<i64>,
}

#[derive(Deserialize)]
struct SubtaskPayload {
    id: i64,
    status: String,
    stored_status: Option<String>,
    paused_by_parent: bool,
}

#[derive(Deserialize)]
struct RelationPayload {
    id: i64,
    from_task_id: i64,
    from_task_key: String,
    to_task_id: i64,
    to_task_key: String,
    kind: String,
}

#[derive(Deserialize)]
struct TaskDetailPayload {
    status: String,
    stored_status: Option<String>,
    paused_by_parent: bool,
    subtasks: Vec<SubtaskPayload>,
    relations: Vec<RelationPayload>,
}

#[derive(Deserialize)]
struct OverviewPayload {
    latest_cursor: i64,
    tasks: Vec<TaskPayload>,
}

#[derive(Deserialize)]
struct BoardEventPayload {
    seq: i64,
    kind: String,
    actor_label: String,
}

#[derive(Deserialize)]
struct BoardChangesPayload {
    status: String,
    from_cursor: Option<i64>,
    next_cursor: i64,
    latest_cursor: i64,
    returned_count: usize,
    has_more: bool,
    remaining_count: usize,
    filtered_out_count: usize,
    summary: String,
    events: Vec<BoardEventPayload>,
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
struct CreateRelationSchema {
    properties: CreateRelationProperties,
}

#[derive(Deserialize)]
struct CreateRelationProperties {
    kind: StatusEnumProperty,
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

    let parent = store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Parent"),
            description: String::new(),
            status: Some(TaskStatus::InProgress),
            track: Some(TaskTrack::Manual),
            task_type: None,
        },
        None,
    )?;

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

    let parent = store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Orch Parent"),
            description: String::new(),
            status: Some(TaskStatus::InProgress),
            track: Some(TaskTrack::Orchestrated),
            task_type: None,
        },
        None,
    )?;
    let sub = store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            parent_task_id: Some(parent.id),
            milestone_id: None,
            title: String::from("Orch Sub"),
            description: String::new(),
            status: None,
            track: None,
            task_type: None,
        },
        None,
    )?;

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

    for (role, expects_done, expects_recorded) in [
        (McpRole::ProjectManager, true, true),
        (McpRole::ManualSession, true, false),
        (McpRole::OrchestratedAgent, false, false),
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
        assert_eq!(
            schema
                .properties
                .status
                .allowed
                .iter()
                .any(|status| status == "recorded"),
            expects_recorded
        );
        assert_eq!(
            move_tool.description.contains("shelved back to `recorded`"),
            expects_recorded
        );

        let update_tool = tools.iter().find(|tool| tool.name == "board_update_task");
        assert_eq!(update_tool.is_some(), role == McpRole::ProjectManager);
        if let Some(update_tool) = update_tool {
            let update_schema: MoveStatusSchema =
                serde_json::from_value(update_tool.input_schema.clone())?;
            assert_eq!(
                update_schema
                    .properties
                    .status
                    .allowed
                    .iter()
                    .any(|status| status == "recorded"),
                expects_recorded
            );
        }
    }

    Ok(())
}

fn create_top_task(
    store: &SqliteStore,
    project_id: &ProjectId,
    title: &str,
    status: TaskStatus,
    track: TaskTrack,
) -> Result<TaskId, StoreError> {
    store
        .create_task(
            &NewTask {
                project_id: project_id.clone(),
                parent_task_id: None,
                milestone_id: None,
                title: title.to_owned(),
                description: String::new(),
                status: Some(status),
                track: Some(track),
                task_type: None,
            },
            None,
        )
        .map(|task| task.id)
}

fn create_subtask_row(
    store: &SqliteStore,
    project_id: &ProjectId,
    parent_id: TaskId,
    title: &str,
) -> Result<TaskId, StoreError> {
    store
        .create_task(
            &NewTask {
                project_id: project_id.clone(),
                parent_task_id: Some(parent_id),
                milestone_id: None,
                title: title.to_owned(),
                description: String::new(),
                status: None,
                track: None,
                task_type: None,
            },
            None,
        )
        .map(|task| task.id)
}

#[tokio::test]
async fn project_manager_can_shelve_top_level_ready_and_in_progress_and_pauses_subtasks()
-> Result<(), Box<dyn Error>> {
    let (dir, store, project_id) = setup_store("beamshift-mcp-pm-shelve-ok")?;
    assert!(dir.path.is_dir());
    let pm = principal(&project_id, McpRole::ProjectManager);

    let ready_top = create_top_task(
        &store,
        &project_id,
        "Ready Top",
        TaskStatus::Ready,
        TaskTrack::Manual,
    )?;
    let ready_for_update = create_top_task(
        &store,
        &project_id,
        "Ready For Update",
        TaskStatus::Ready,
        TaskTrack::Manual,
    )?;
    let parent = create_top_task(
        &store,
        &project_id,
        "In Progress Parent",
        TaskStatus::InProgress,
        TaskTrack::Manual,
    )?;
    let active_sub = create_subtask_row(&store, &project_id, parent, "Active Sub")?;
    let done_sub = create_subtask_row(&store, &project_id, parent, "Done Sub")?;
    assert_eq!(
        mcp_move(&store, &pm, active_sub.as_i64(), "in_progress")
            .await?
            .status,
        "in_progress"
    );
    assert_eq!(
        mcp_move(&store, &pm, done_sub.as_i64(), "done")
            .await?
            .status,
        "done"
    );

    let shelved_ready = mcp_move(&store, &pm, ready_top.as_i64(), "recorded").await?;
    assert_eq!(shelved_ready.status, "recorded");
    assert_eq!(shelved_ready.stored_status.as_deref(), Some("recorded"));

    let shelved_via_update: TaskPayload = decode_ok_json(
        handle_update_task(
            &store,
            &pm,
            Some(json!({ "task_id": ready_for_update.as_i64(), "status": "recorded" })),
        )
        .await
        .map_err(|err| err.to_string())?,
    )?;
    assert_eq!(shelved_via_update.status, "recorded");
    assert_eq!(
        shelved_via_update.stored_status.as_deref(),
        Some("recorded")
    );

    let shelved_parent = mcp_move(&store, &pm, parent.as_i64(), "recorded").await?;
    assert_eq!(shelved_parent.status, "recorded");
    assert!(!shelved_parent.paused_by_parent);

    let detail: TaskDetailPayload = decode_ok_json(
        handle_get_task(&store, &pm, Some(json!({ "task_id": parent.as_i64() })))
            .await
            .map_err(|err| err.to_string())?,
    )?;
    assert_eq!(detail.subtasks.len(), 2);
    assert_eq!(detail.subtasks[0].status, "recorded");
    assert_eq!(
        detail.subtasks[0].stored_status.as_deref(),
        Some("in_progress")
    );
    assert!(detail.subtasks[0].paused_by_parent);
    assert_eq!(detail.subtasks[1].status, "recorded");
    assert_eq!(detail.subtasks[1].stored_status.as_deref(), Some("done"));
    assert!(detail.subtasks[1].paused_by_parent);

    for target in ["ready", "in_progress", "in_review", "done"] {
        assert!(matches!(
            handle_move_task_status(
                &store,
                &pm,
                Some(json!({ "task_id": ready_top.as_i64(), "status": target })),
            )
            .await,
            Err(ToolCallError::Store(StoreError::TaskWriteRefused(
                TaskWriteRefusal::StatusTransitionNotAllowed {
                    from: TaskStatus::Recorded,
                    ..
                }
            )))
        ));
    }

    Ok(())
}

#[tokio::test]
async fn project_manager_cannot_shelve_in_review_done_or_subtasks() -> Result<(), Box<dyn Error>> {
    let (dir, store, project_id) = setup_store("beamshift-mcp-pm-shelve-deny")?;
    assert!(dir.path.is_dir());
    let pm = principal(&project_id, McpRole::ProjectManager);

    let parent = create_top_task(
        &store,
        &project_id,
        "In Progress Parent",
        TaskStatus::InProgress,
        TaskTrack::Manual,
    )?;
    let active_sub = create_subtask_row(&store, &project_id, parent, "Active Sub")?;
    assert_eq!(
        mcp_move(&store, &pm, active_sub.as_i64(), "in_progress")
            .await?
            .status,
        "in_progress"
    );
    let in_review_top = create_top_task(
        &store,
        &project_id,
        "In Review Top",
        TaskStatus::InReview,
        TaskTrack::Manual,
    )?;
    let done_top = create_top_task(
        &store,
        &project_id,
        "Done Top",
        TaskStatus::Done,
        TaskTrack::Manual,
    )?;

    for (task_id, expected_from) in [
        (active_sub.as_i64(), TaskStatus::InProgress),
        (in_review_top.as_i64(), TaskStatus::InReview),
        (done_top.as_i64(), TaskStatus::Done),
    ] {
        let args = json!({ "task_id": task_id, "status": "recorded" });
        for outcome in [
            handle_move_task_status(&store, &pm, Some(args.clone())).await,
            handle_update_task(&store, &pm, Some(args)).await,
        ] {
            assert!(matches!(
                outcome,
                Err(ToolCallError::Store(StoreError::TaskWriteRefused(
                    TaskWriteRefusal::StatusTransitionNotAllowed {
                        from,
                        to: TaskStatus::Recorded,
                        ..
                    }
                ))) if from == expected_from
            ));
        }
    }

    Ok(())
}

#[tokio::test]
async fn project_manager_cannot_reparent_in_review_or_done_into_recorded_parent()
-> Result<(), Box<dyn Error>> {
    let (dir, store, project_id) = setup_store("beamshift-mcp-pm-reparent-recorded")?;
    assert!(dir.path.is_dir());
    let pm = principal(&project_id, McpRole::ProjectManager);

    let recorded_parent = create_top_task(
        &store,
        &project_id,
        "Recorded Parent",
        TaskStatus::Recorded,
        TaskTrack::Manual,
    )?;
    let parent = create_top_task(
        &store,
        &project_id,
        "In Progress Parent",
        TaskStatus::InProgress,
        TaskTrack::Manual,
    )?;
    let done_sub = create_subtask_row(&store, &project_id, parent, "Done Sub")?;
    assert_eq!(
        mcp_move(&store, &pm, done_sub.as_i64(), "done")
            .await?
            .status,
        "done"
    );
    let in_review_top = create_top_task(
        &store,
        &project_id,
        "In Review Top",
        TaskStatus::InReview,
        TaskTrack::Manual,
    )?;
    let done_top = create_top_task(
        &store,
        &project_id,
        "Done Top",
        TaskStatus::Done,
        TaskTrack::Manual,
    )?;

    for (task_id, expected_from) in [
        (in_review_top.as_i64(), TaskStatus::InReview),
        (done_sub.as_i64(), TaskStatus::Done),
    ] {
        assert!(matches!(
            handle_update_task(
                &store,
                &pm,
                Some(json!({
                    "task_id": task_id,
                    "parent_task_id": recorded_parent.as_i64()
                })),
            )
            .await,
            Err(ToolCallError::Store(StoreError::TaskWriteRefused(
                TaskWriteRefusal::StatusTransitionNotAllowed {
                    from,
                    to: TaskStatus::Recorded,
                    ..
                }
            ))) if from == expected_from
        ));
    }
    assert!(matches!(
        handle_update_task(
            &store,
            &pm,
            Some(json!({
                "task_id": done_top.as_i64(),
                "parent_task_id": recorded_parent.as_i64()
            })),
        )
        .await,
        Err(ToolCallError::Store(StoreError::TaskWriteRefused(
            TaskWriteRefusal::StatusNotAllowed {
                status: TaskStatus::Done,
                ..
            }
        )))
    ));

    Ok(())
}

async fn mcp_reparent(
    store: &Arc<SqliteStore>,
    actor: &McpPrincipal,
    task_id: TaskId,
    parent_task_id: Option<TaskId>,
) -> Result<CallToolResult, ToolCallError> {
    handle_update_task(
        store,
        actor,
        Some(json!({
            "task_id": task_id.as_i64(),
            "parent_task_id": parent_task_id.map(TaskId::as_i64)
        })),
    )
    .await
}

async fn mcp_reparent_ok(
    store: &Arc<SqliteStore>,
    actor: &McpPrincipal,
    task_id: TaskId,
    parent_task_id: Option<TaskId>,
) -> Result<TaskPayload, Box<dyn Error>> {
    let result = mcp_reparent(store, actor, task_id, parent_task_id).await?;
    decode_ok_json(result)
}

#[tokio::test]
async fn project_manager_can_reparent_unstarted_recorded_tasks_without_status_change()
-> Result<(), Box<dyn Error>> {
    let (dir, store, project_id) = setup_store("beamshift-mcp-pm-reparent-recorded-ok")?;
    assert!(dir.path.is_dir());
    let pm = principal(&project_id, McpRole::ProjectManager);
    let manual = principal(&project_id, McpRole::ManualSession);

    let parent_a = create_top_task(
        &store,
        &project_id,
        "Recorded Parent A",
        TaskStatus::Recorded,
        TaskTrack::Manual,
    )?;
    let parent_b = create_top_task(
        &store,
        &project_id,
        "Recorded Parent B",
        TaskStatus::Recorded,
        TaskTrack::Manual,
    )?;
    let task = create_top_task(
        &store,
        &project_id,
        "Recorded Child Candidate",
        TaskStatus::Recorded,
        TaskTrack::Manual,
    )?;

    for next_parent in [Some(parent_a), Some(parent_b), None] {
        let updated = mcp_reparent_ok(&store, &pm, task, next_parent).await?;
        assert_eq!(updated.parent_task_id, next_parent.map(TaskId::as_i64));
        assert_eq!(updated.status, "recorded");
        assert_eq!(updated.stored_status, None);
        assert!(!updated.paused_by_parent);
    }

    assert!(matches!(
        mcp_reparent(&store, &manual, task, Some(parent_a)).await,
        Err(ToolCallError::ToolNotAllowed(BoardTool::UpdateTask))
    ));

    let ready_top = create_top_task(
        &store,
        &project_id,
        "Ready Top",
        TaskStatus::Ready,
        TaskTrack::Manual,
    )?;
    assert!(matches!(
        mcp_reparent(&store, &manual, ready_top, Some(parent_a)).await,
        Err(ToolCallError::ToolNotAllowed(BoardTool::UpdateTask))
    ));

    Ok(())
}

#[tokio::test]
async fn project_manager_recorded_reparent_blocks_promotion_and_explicit_status()
-> Result<(), Box<dyn Error>> {
    let (dir, store, project_id) = setup_store("beamshift-mcp-pm-reparent-recorded-deny")?;
    assert!(dir.path.is_dir());
    let pm = principal(&project_id, McpRole::ProjectManager);

    let parent_a = create_top_task(
        &store,
        &project_id,
        "Rec A",
        TaskStatus::Recorded,
        TaskTrack::Manual,
    )?;
    let parent_b = create_top_task(
        &store,
        &project_id,
        "Rec B",
        TaskStatus::Recorded,
        TaskTrack::Manual,
    )?;
    let ready_parent = create_top_task(
        &store,
        &project_id,
        "Ready",
        TaskStatus::Ready,
        TaskTrack::Manual,
    )?;
    let active_parent = create_top_task(
        &store,
        &project_id,
        "Active",
        TaskStatus::InProgress,
        TaskTrack::Manual,
    )?;
    let review_parent = create_top_task(
        &store,
        &project_id,
        "Review",
        TaskStatus::InReview,
        TaskTrack::Manual,
    )?;
    let done_parent = create_top_task(
        &store,
        &project_id,
        "Done",
        TaskStatus::Done,
        TaskTrack::Manual,
    )?;
    let recorded_top = create_top_task(
        &store,
        &project_id,
        "Rec Top",
        TaskStatus::Recorded,
        TaskTrack::Manual,
    )?;
    let recorded_sub = create_subtask_row(&store, &project_id, parent_a, "Rec Sub")?;

    for task_id in [recorded_top, recorded_sub] {
        for target in [ready_parent, active_parent] {
            assert!(matches!(
                mcp_reparent(&store, &pm, task_id, Some(target)).await,
                Err(ToolCallError::Store(StoreError::TaskWriteRefused(
                    TaskWriteRefusal::StatusTransitionNotAllowed {
                        from: TaskStatus::Recorded,
                        to: TaskStatus::Ready,
                        ..
                    }
                )))
            ));
        }
        for target in [review_parent, done_parent] {
            assert!(matches!(
                mcp_reparent(&store, &pm, task_id, Some(target)).await,
                Err(ToolCallError::Store(StoreError::BoardTransition(
                    BoardTransitionError::CannotNestIntoParentStatus { .. }
                )))
            ));
        }
    }

    for args in [
        json!({ "task_id": recorded_sub.as_i64(), "status": "recorded" }),
        json!({ "task_id": recorded_sub.as_i64(), "parent_task_id": parent_b.as_i64(), "status": "recorded" }),
        json!({ "task_id": recorded_top.as_i64(), "parent_task_id": parent_a.as_i64(), "status": "recorded" }),
    ] {
        assert!(matches!(
            handle_update_task(&store, &pm, Some(args)).await,
            Err(ToolCallError::Store(StoreError::TaskWriteRefused(
                TaskWriteRefusal::StatusTransitionNotAllowed {
                    from: TaskStatus::Recorded,
                    to: TaskStatus::Recorded,
                    ..
                }
            )))
        ));
    }

    Ok(())
}

#[tokio::test]
async fn recorded_reparent_blocks_paused_subtasks() -> Result<(), Box<dyn Error>> {
    let (dir, store, project_id) = setup_store("beamshift-mcp-pm-reparent-paused-deny")?;
    assert!(dir.path.is_dir());
    let pm = principal(&project_id, McpRole::ProjectManager);

    let recorded_parent = create_top_task(
        &store,
        &project_id,
        "Rec Parent",
        TaskStatus::Recorded,
        TaskTrack::Manual,
    )?;
    let active_parent = create_top_task(
        &store,
        &project_id,
        "Active",
        TaskStatus::InProgress,
        TaskTrack::Manual,
    )?;

    let paused_in_progress =
        create_subtask_row(&store, &project_id, active_parent, "Paused Active")?;
    assert_eq!(
        mcp_move(&store, &pm, paused_in_progress.as_i64(), "in_progress")
            .await?
            .status,
        "in_progress"
    );
    let paused_done = create_subtask_row(&store, &project_id, active_parent, "Paused Done")?;
    assert_eq!(
        mcp_move(&store, &pm, paused_done.as_i64(), "done")
            .await?
            .status,
        "done"
    );
    assert_eq!(
        mcp_move(&store, &pm, active_parent.as_i64(), "recorded")
            .await?
            .status,
        "recorded"
    );

    for paused_sub in [paused_in_progress, paused_done] {
        for next_parent in [None, Some(recorded_parent)] {
            assert!(matches!(
                mcp_reparent(&store, &pm, paused_sub, next_parent).await,
                Err(ToolCallError::Store(StoreError::TaskWriteRefused(
                    TaskWriteRefusal::StatusNotAllowed {
                        status: TaskStatus::Recorded,
                        ..
                    }
                )))
            ));
        }
    }

    Ok(())
}

#[tokio::test]
async fn recorded_reparent_blocks_attenuated_subagent_bypasses() -> Result<(), Box<dyn Error>> {
    use beamshift_core::subagent::{SubagentAttenuation, SubagentId};

    let (dir, store, project_id) = setup_store("beamshift-mcp-pm-reparent-subagent-deny")?;
    assert!(dir.path.is_dir());
    let pm = principal(&project_id, McpRole::ProjectManager);

    let recorded_parent = create_top_task(
        &store,
        &project_id,
        "Rec Parent",
        TaskStatus::Recorded,
        TaskTrack::Manual,
    )?;
    let recorded_orch_parent = create_top_task(
        &store,
        &project_id,
        "Rec Orch",
        TaskStatus::Recorded,
        TaskTrack::Orchestrated,
    )?;
    let recorded_top = create_top_task(
        &store,
        &project_id,
        "Rec Top",
        TaskStatus::Recorded,
        TaskTrack::Manual,
    )?;

    let track_only_subagent = pm.attenuate_for_subagent(
        String::from("jti-track-only"),
        SubagentId::new(201),
        "Track Only",
        &SubagentAttenuation {
            allowed_permissions: Some(BTreeSet::from([
                McpPermission::BoardTasksRead,
                McpPermission::BoardTasksSetTrack,
            ])),
            ..SubagentAttenuation::default()
        },
    )?;
    assert!(matches!(
        mcp_reparent(
            &store,
            &track_only_subagent,
            recorded_top,
            Some(recorded_parent)
        )
        .await,
        Err(ToolCallError::MissingPermission(
            McpPermission::BoardTasksEditFields
        ))
    ));

    let no_track_subagent = pm.attenuate_for_subagent(
        String::from("jti-no-track"),
        SubagentId::new(202),
        "No Track Change",
        &SubagentAttenuation {
            allowed_permissions: Some(BTreeSet::from([
                McpPermission::BoardTasksRead,
                McpPermission::BoardTasksEditFields,
            ])),
            ..SubagentAttenuation::default()
        },
    )?;
    assert!(matches!(
        mcp_reparent(
            &store,
            &no_track_subagent,
            recorded_top,
            Some(recorded_orch_parent)
        )
        .await,
        Err(ToolCallError::Store(StoreError::TaskWriteRefused(
            TaskWriteRefusal::TrackChangeNotAllowed {
                from: TaskTrack::Manual,
                to: TaskTrack::Orchestrated,
                ..
            }
        )))
    ));

    Ok(())
}

#[tokio::test]
async fn manual_session_and_orchestrated_agent_cannot_shelve_tasks_to_recorded()
-> Result<(), Box<dyn Error>> {
    let (dir, store, project_id) = setup_store("beamshift-mcp-non-pm-shelve")?;
    assert!(dir.path.is_dir());
    let manual = principal(&project_id, McpRole::ManualSession);
    let orch = principal(&project_id, McpRole::OrchestratedAgent);

    let ready_top = create_top_task(
        &store,
        &project_id,
        "Ready Top",
        TaskStatus::Ready,
        TaskTrack::Manual,
    )?;
    let in_progress_top = create_top_task(
        &store,
        &project_id,
        "Active Top",
        TaskStatus::InProgress,
        TaskTrack::Manual,
    )?;
    let orch_ready = create_top_task(
        &store,
        &project_id,
        "Orch Ready",
        TaskStatus::Ready,
        TaskTrack::Orchestrated,
    )?;
    let orch_active = create_top_task(
        &store,
        &project_id,
        "Orch Active",
        TaskStatus::InProgress,
        TaskTrack::Orchestrated,
    )?;

    for (actor, task_id) in [
        (&manual, ready_top.as_i64()),
        (&manual, in_progress_top.as_i64()),
        (&orch, orch_ready.as_i64()),
        (&orch, orch_active.as_i64()),
    ] {
        assert!(matches!(
            handle_move_task_status(
                &store,
                actor,
                Some(json!({ "task_id": task_id, "status": "recorded" })),
            )
            .await,
            Err(ToolCallError::TargetStatusNotAllowed(TaskStatus::Recorded))
        ));
    }
    assert!(matches!(
        handle_update_task(
            &store,
            &manual,
            Some(json!({ "task_id": ready_top.as_i64(), "status": "recorded" })),
        )
        .await,
        Err(ToolCallError::ToolNotAllowed(BoardTool::UpdateTask))
    ));

    Ok(())
}

#[tokio::test]
async fn status_free_promote_of_done_and_paused_subtasks_is_rejected() -> Result<(), Box<dyn Error>>
{
    let (dir, store, project_id) = setup_store("beamshift-mcp-promote-guard")?;
    assert!(dir.path.is_dir());
    let pm = principal(&project_id, McpRole::ProjectManager);
    let manual = principal(&project_id, McpRole::ManualSession);

    let parent = store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Active Parent"),
            description: String::new(),
            status: Some(TaskStatus::InProgress),
            track: Some(TaskTrack::Manual),
            task_type: None,
        },
        None,
    )?;
    let sub = store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            parent_task_id: Some(parent.id),
            milestone_id: None,
            title: String::from("Subtask"),
            description: String::new(),
            status: None,
            track: None,
            task_type: None,
        },
        None,
    )?;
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
        Err(ToolCallError::ToolNotAllowed(BoardTool::UpdateTask))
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

    let parent = store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Active Parent"),
            description: String::new(),
            status: Some(TaskStatus::InProgress),
            track: Some(TaskTrack::Manual),
            task_type: None,
        },
        None,
    )?;
    let top_in_review = store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Top In Review"),
            description: String::new(),
            status: Some(TaskStatus::InReview),
            track: Some(TaskTrack::Manual),
            task_type: None,
        },
        None,
    )?;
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

    let parent = store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Parent"),
            description: String::new(),
            status: Some(TaskStatus::InProgress),
            track: Some(TaskTrack::Manual),
            task_type: None,
        },
        None,
    )?;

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
        .create_task(
            &NewTask {
                project_id: project_id.clone(),
                parent_task_id: None,
                milestone_id: None,
                title: String::from("Design task"),
                description: String::new(),
                status: Some(TaskStatus::InProgress),
                track: Some(TaskTrack::Manual),
                task_type: None,
            },
            None,
        )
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

    let invocation = call_tool_with_test_ctx(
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
async fn project_manager_attaches_draft_from_manager_workspace() -> Result<(), TrackMcpTestError> {
    let (dir, store, project_id) = setup_changes_store("beamshift-mcp-draft-pm")?;
    let conv = store.create_conversation(&project_id)?;
    let conv_id = conv.id;
    let pm = McpPrincipal::for_role(
        String::from("jti-pm"),
        McpSubject::ManagerConversation(conv_id),
        project_id.clone(),
        McpRole::ProjectManager,
        String::from("Project Manager"),
    );

    let task = store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Landing page"),
            description: String::new(),
            status: Some(TaskStatus::InProgress),
            track: Some(TaskTrack::Manual),
            task_type: None,
        },
        None,
    )?;

    let workspace = workspace_dir_for(&dir.path, conv_id);
    let draft_source = workspace.join("design/landing.html");
    if let Some(parent) = draft_source.parent() {
        fs::create_dir_all(parent)?;
    }
    let expected_body = "<h1>Landing Draft</h1>";
    fs::write(&draft_source, expected_body)?;

    let invocation = call_tool_with_test_ctx(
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
        return Err(TrackMcpTestError::UnexpectedInvocation);
    };
    let created: DraftPayload = decode_typed_payload(tool_result)?;
    assert_eq!(created.task_id, Some(task.id.as_i64()));
    assert_eq!(created.kind, DraftKind::Design.as_str());
    assert_eq!(created.title, "Landing layout");
    assert_eq!(created.file_path, "design/landing.html");
    assert_eq!(created.status, DraftStatus::Waiting.as_str());

    let board = store.load_board(&project_id)?;
    let stored = board
        .drafts
        .iter()
        .find(|draft| draft.id.as_i64() == created.id)
        .ok_or(TrackMcpTestError::MissingStoredDraft)?;
    assert_eq!(stored.last_touched_conversation_id, Some(conv_id));
    let stored_name = stored
        .stored_file
        .as_deref()
        .ok_or(TrackMcpTestError::MissingManagedFilename)?;
    let (mut file, meta, rel_path) = open_managed_draft_file(&dir.path, &project_id, stored_name)?;
    assert_eq!(usize::try_from(meta.len()), Ok(expected_body.len()));
    assert_eq!(rel_path, PathBuf::from(stored_name));
    let mut actual_body = String::new();
    let bytes_read = file.read_to_string(&mut actual_body)?;
    assert_eq!(bytes_read, expected_body.len());
    assert_eq!(actual_body, expected_body);

    let abs_ok = handle_attach_draft(
        &store,
        &dir.path,
        &pm,
        Some(json!({
            "task_id": task.id.as_i64(),
            "kind": "design",
            "title": "Absolute in workspace",
            "file_path": draft_source.to_string_lossy()
        })),
    )
    .await;
    assert!(abs_ok.is_ok());

    let rejected_technical = handle_attach_draft(
        &store,
        &dir.path,
        &pm,
        Some(json!({
            "task_id": task.id.as_i64(),
            "kind": "technical",
            "title": "Rejected technical draft",
            "file_path": "design/landing.html"
        })),
    )
    .await;
    assert!(matches!(
        rejected_technical,
        Err(ToolCallError::InvalidDraftKind(_))
    ));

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
        .create_task(
            &NewTask {
                project_id: project_id.clone(),
                parent_task_id: None,
                milestone_id: None,
                title: String::from("Confinement task"),
                description: String::new(),
                status: Some(TaskStatus::InProgress),
                track: Some(TaskTrack::Manual),
                task_type: None,
            },
            None,
        )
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

#[derive(Debug)]
enum TrackMcpTestError {
    Io(std::io::Error),
    Store(StoreError),
    Json(serde_json::Error),
    Tool(ToolCallError),
    OpenDraft(OpenManagedDraftError),
    MissingTextContent,
    UnexpectedInvocation,
    MissingStoredDraft,
    MissingManagedFilename,
}

impl fmt::Display for TrackMcpTestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(formatter),
            Self::Store(err) => err.fmt(formatter),
            Self::Json(err) => err.fmt(formatter),
            Self::Tool(err) => err.fmt(formatter),
            Self::OpenDraft(err) => err.fmt(formatter),
            Self::MissingTextContent => formatter.write_str("missing text content"),
            Self::UnexpectedInvocation => formatter.write_str("expected ToolInvocation::Result"),
            Self::MissingStoredDraft => formatter.write_str("missing stored draft in board"),
            Self::MissingManagedFilename => formatter.write_str("missing managed draft filename"),
        }
    }
}

impl Error for TrackMcpTestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Store(err) => Some(err),
            Self::Json(err) => Some(err),
            Self::OpenDraft(err) => Some(err),
            Self::Tool(_)
            | Self::MissingTextContent
            | Self::UnexpectedInvocation
            | Self::MissingStoredDraft
            | Self::MissingManagedFilename => None,
        }
    }
}

impl From<std::io::Error> for TrackMcpTestError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<StoreError> for TrackMcpTestError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

impl From<serde_json::Error> for TrackMcpTestError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err)
    }
}

impl From<ToolCallError> for TrackMcpTestError {
    fn from(err: ToolCallError) -> Self {
        Self::Tool(err)
    }
}

impl From<OpenManagedDraftError> for TrackMcpTestError {
    fn from(err: OpenManagedDraftError) -> Self {
        Self::OpenDraft(err)
    }
}

fn decode_typed_payload<T: serde::de::DeserializeOwned>(
    result: CallToolResult,
) -> Result<T, TrackMcpTestError> {
    assert_ne!(result.is_error, Some(true));
    let Some(ToolContent::Text { text }) = result.content.into_iter().next() else {
        return Err(TrackMcpTestError::MissingTextContent);
    };
    Ok(serde_json::from_str(&text)?)
}

async fn call_changes(
    store: &Arc<SqliteStore>,
    actor: &McpPrincipal,
    args: serde_json::Value,
) -> Result<BoardChangesPayload, TrackMcpTestError> {
    decode_typed_payload(handle_get_changes(store, actor, Some(args)).await?)
}

fn setup_changes_store(
    prefix: &str,
) -> Result<(TempDirGuard, Arc<SqliteStore>, ProjectId), TrackMcpTestError> {
    let dir = TempDirGuard::new(prefix)?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let project_id = ProjectId::new("proj-changes");
    let created = store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("Changes Project"),
        root_path: dir.path.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(created.id, project_id);
    Ok((dir, store, project_id))
}

#[tokio::test]
async fn board_get_changes_covers_bootstrap_up_to_date_pagination_and_filtered_empty()
-> Result<(), TrackMcpTestError> {
    let (dir, store, project_id) = setup_changes_store("beamshift-mcp-changes")?;
    assert!(dir.path.is_dir());
    let pm = principal(&project_id, McpRole::ProjectManager);
    let manual = principal(&project_id, McpRole::ManualSession);

    let t1 = store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Initial manual"),
            description: String::new(),
            status: Some(TaskStatus::Ready),
            track: Some(TaskTrack::Manual),
            task_type: None,
        },
        None,
    )?;
    assert!(t1.id.as_i64() > 0);

    let overview: OverviewPayload =
        decode_typed_payload(handle_get_overview(&store, &pm, None).await?)?;
    assert_eq!(overview.latest_cursor, 1);

    let bootstrap = call_changes(&store, &pm, json!({})).await?;
    assert_eq!(bootstrap.status, "bootstrap");
    assert_eq!(bootstrap.from_cursor, None);
    assert_eq!(bootstrap.next_cursor, 1);
    assert_eq!(bootstrap.latest_cursor, 1);
    assert!(bootstrap.events.is_empty());
    assert!(bootstrap.summary.contains("after_cursor: 1"));

    let up_to_date = call_changes(&store, &pm, json!({ "after_cursor": 1 })).await?;
    assert_eq!(up_to_date.status, "up_to_date");
    assert_eq!(up_to_date.next_cursor, 1);
    assert!(up_to_date.events.is_empty());

    let pm_guard = pm.task_write_guard(false);
    for idx in 1..=3 {
        let task = store.create_task(
            &NewTask {
                project_id: project_id.clone(),
                parent_task_id: None,
                milestone_id: None,
                title: format!("Orch {idx}"),
                description: String::new(),
                status: Some(TaskStatus::Ready),
                track: Some(TaskTrack::Orchestrated),
                task_type: None,
            },
            Some(&pm_guard),
        )?;
        assert!(task.id.as_i64() > 0);
    }

    let page1 = call_changes(&store, &pm, json!({ "after_cursor": 1, "limit": 2 })).await?;
    assert_eq!(page1.status, "changes_available");
    assert_eq!(page1.returned_count, 2);
    assert!(page1.has_more);
    assert_eq!(page1.remaining_count, 1);
    assert_eq!(page1.next_cursor, page1.events[1].seq);
    assert_eq!(page1.events[0].kind, "task_created");
    assert_eq!(page1.events[0].actor_label, "Test Agent");

    let page2 = call_changes(
        &store,
        &pm,
        json!({ "after_cursor": page1.next_cursor, "limit": 2 }),
    )
    .await?;
    assert_eq!(page2.status, "changes_available");
    assert_eq!(page2.returned_count, 1);
    assert!(!page2.has_more);
    assert_eq!(page2.remaining_count, 0);
    assert_eq!(page2.next_cursor, page2.latest_cursor);

    let pm_excl_self = call_changes(
        &store,
        &pm,
        json!({ "after_cursor": 1, "exclude_self": true }),
    )
    .await?;
    assert_eq!(pm_excl_self.status, "filtered_empty");
    assert_eq!(pm_excl_self.filtered_out_count, 3);
    assert_eq!(pm_excl_self.next_cursor, pm_excl_self.latest_cursor);
    assert!(pm_excl_self.events.is_empty());

    let manual_filtered = call_changes(&store, &manual, json!({ "after_cursor": 1 })).await?;
    assert_eq!(manual_filtered.status, "filtered_empty");
    assert_eq!(manual_filtered.filtered_out_count, 3);
    assert_eq!(manual_filtered.next_cursor, manual_filtered.latest_cursor);
    assert!(manual_filtered.events.is_empty());

    Ok(())
}

#[tokio::test]
async fn board_get_changes_filters_milestones_without_permission_and_honors_exclude_self()
-> Result<(), TrackMcpTestError> {
    let (dir, store, project_id) = setup_changes_store("beamshift-mcp-changes-perms")?;
    assert!(dir.path.is_dir());
    let manual = principal(&project_id, McpRole::ManualSession);

    let manual_guard = manual.task_write_guard(false);
    let own_manual = store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Manual own"),
            description: String::new(),
            status: Some(TaskStatus::Ready),
            track: Some(TaskTrack::Manual),
            task_type: None,
        },
        Some(&manual_guard),
    )?;
    assert!(own_manual.id.as_i64() > 0);
    let milestone = store.create_milestone(
        &beamshift_core::board::NewMilestone {
            project_id: project_id.clone(),
            title: String::from("M-priv"),
            description: String::new(),
        },
        &BoardEventActor::user(),
    )?;
    assert!(milestone.id.as_i64() > 0);

    let manual_includes_self = call_changes(
        &store,
        &manual,
        json!({ "after_cursor": 0, "exclude_self": false }),
    )
    .await?;
    assert_eq!(manual_includes_self.returned_count, 2);

    let mut manual_no_milestones = manual.clone();
    let removed = manual_no_milestones
        .permissions
        .remove(&McpPermission::BoardMilestonesRead);
    assert!(removed);
    let manual_no_ms_changes = call_changes(
        &store,
        &manual_no_milestones,
        json!({ "after_cursor": 0, "exclude_self": true }),
    )
    .await?;
    assert_eq!(manual_no_ms_changes.status, "filtered_empty");
    assert_eq!(manual_no_ms_changes.filtered_out_count, 2);

    Ok(())
}

struct TrackTestFixture {
    dir: TempDirGuard,
    store: Arc<SqliteStore>,
    project_id: ProjectId,
    orch_parent_id: beamshift_core::board::TaskId,
    manual_parent_id: beamshift_core::board::TaskId,
}

fn setup_track_fixture(prefix: &str) -> Result<TrackTestFixture, TrackMcpTestError> {
    let dir = TempDirGuard::new(prefix)?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let project_id = ProjectId::new("proj-mcp-track");
    let created_project = store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("MCP Track Project"),
        root_path: dir.path.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(created_project.id, project_id);

    let orch_parent = store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Orch Parent"),
            description: String::new(),
            status: Some(TaskStatus::InProgress),
            track: Some(TaskTrack::Orchestrated),
            task_type: None,
        },
        None,
    )?;
    let manual_parent = store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Manual Parent"),
            description: String::new(),
            status: Some(TaskStatus::InProgress),
            track: Some(TaskTrack::Manual),
            task_type: None,
        },
        None,
    )?;
    Ok(TrackTestFixture {
        dir,
        store,
        project_id,
        orch_parent_id: orch_parent.id,
        manual_parent_id: manual_parent.id,
    })
}

#[tokio::test]
async fn mcp_subtask_inherits_parent_track_and_rejects_mismatch() -> Result<(), TrackMcpTestError> {
    let fixture = setup_track_fixture("beamshift-mcp-sub-track")?;
    assert!(fixture.dir.path.is_dir());
    let pm = principal(&fixture.project_id, McpRole::ProjectManager);

    let orch_sub: TaskPayload = decode_typed_payload(
        handle_create_task(
            &fixture.store,
            &pm,
            Some(json!({
                "title": "Inherited Orch Sub",
                "parent_task_id": fixture.orch_parent_id.as_i64()
            })),
        )
        .await?,
    )?;
    assert_eq!(orch_sub.track, "orchestrated");

    let mismatch_create = handle_create_task(
        &fixture.store,
        &pm,
        Some(json!({
            "title": "Mismatched Sub",
            "parent_task_id": fixture.orch_parent_id.as_i64(),
            "track": "manual"
        })),
    )
    .await;
    assert!(matches!(
        mismatch_create,
        Err(ToolCallError::Store(StoreError::BoardTransition(
            BoardTransitionError::SubtaskTrackInherited {
                task_id: None,
                parent_task_id,
                parent_track: TaskTrack::Orchestrated,
            }
        ))) if parent_task_id == fixture.orch_parent_id
    ));

    let mismatch_update = handle_update_task(
        &fixture.store,
        &pm,
        Some(json!({
            "task_id": orch_sub.id,
            "track": "manual"
        })),
    )
    .await;
    assert!(matches!(
        mismatch_update,
        Err(ToolCallError::Store(StoreError::BoardTransition(
            BoardTransitionError::SubtaskTrackInherited {
                task_id: Some(task_id),
                parent_task_id,
                parent_track: TaskTrack::Orchestrated,
            }
        ))) if task_id.as_i64() == orch_sub.id && parent_task_id == fixture.orch_parent_id
    ));

    Ok(())
}

#[tokio::test]
async fn mcp_track_restricted_principal_cannot_bypass_via_subtask_inheritance()
-> Result<(), TrackMcpTestError> {
    let fixture = setup_track_fixture("beamshift-mcp-sub-track-guard")?;
    assert!(fixture.dir.path.is_dir());
    let mut manual_only = principal(&fixture.project_id, McpRole::ProjectManager);
    manual_only.allowed_tracks = BTreeSet::from([TaskTrack::Manual]);

    let bypass_attempt = handle_create_task(
        &fixture.store,
        &manual_only,
        Some(json!({
            "title": "Bypass Orch Sub",
            "parent_task_id": fixture.orch_parent_id.as_i64()
        })),
    )
    .await;
    assert!(matches!(
        bypass_attempt,
        Err(ToolCallError::Store(StoreError::TaskWriteRefused(
            TaskWriteRefusal::CreateTrackNotAllowed {
                track: TaskTrack::Orchestrated,
            }
        )))
    ));

    let allowed_manual_sub: TaskPayload = decode_typed_payload(
        handle_create_task(
            &fixture.store,
            &manual_only,
            Some(json!({
                "title": "Allowed Manual Sub",
                "parent_task_id": fixture.manual_parent_id.as_i64()
            })),
        )
        .await?,
    )?;
    assert_eq!(allowed_manual_sub.track, "manual");

    Ok(())
}

fn editor_without_set_track(project_id: &ProjectId) -> McpPrincipal {
    let mut editor = principal(project_id, McpRole::ProjectManager);
    assert!(
        editor
            .permissions
            .remove(&McpPermission::BoardTasksSetTrack)
    );
    editor
}

#[tokio::test]
async fn mcp_subtask_track_without_set_track_permission() -> Result<(), TrackMcpTestError> {
    let fixture = setup_track_fixture("beamshift-mcp-sub-track-no-set")?;
    assert!(fixture.dir.path.is_dir());
    let editor = editor_without_set_track(&fixture.project_id);

    let matching_create: TaskPayload = decode_typed_payload(
        handle_create_task(
            &fixture.store,
            &editor,
            Some(json!({
                "title": "Matching Orch Sub",
                "parent_task_id": fixture.orch_parent_id.as_i64(),
                "track": "orchestrated"
            })),
        )
        .await?,
    )?;
    assert_eq!(matching_create.track, "orchestrated");

    let mismatch_create = handle_create_task(
        &fixture.store,
        &editor,
        Some(json!({
            "title": "Mismatched Manual Sub",
            "parent_task_id": fixture.orch_parent_id.as_i64(),
            "track": "manual"
        })),
    )
    .await;
    assert!(matches!(
        mismatch_create,
        Err(ToolCallError::Store(StoreError::BoardTransition(
            BoardTransitionError::SubtaskTrackInherited {
                task_id: None,
                parent_task_id,
                parent_track: TaskTrack::Orchestrated,
            }
        ))) if parent_task_id == fixture.orch_parent_id
    ));

    let top_level_orch = handle_create_task(
        &fixture.store,
        &editor,
        Some(json!({
            "title": "Top Level Orch",
            "track": "orchestrated"
        })),
    )
    .await;
    assert!(matches!(
        top_level_orch,
        Err(ToolCallError::MissingPermission(
            McpPermission::BoardTasksSetTrack
        ))
    ));

    let matching_update: TaskPayload = decode_typed_payload(
        handle_update_task(
            &fixture.store,
            &editor,
            Some(json!({
                "task_id": matching_create.id,
                "track": "orchestrated"
            })),
        )
        .await?,
    )?;
    assert_eq!(matching_update.track, "orchestrated");

    let mismatch_update = handle_update_task(
        &fixture.store,
        &editor,
        Some(json!({
            "task_id": matching_create.id,
            "track": "manual"
        })),
    )
    .await;
    assert!(matches!(
        mismatch_update,
        Err(ToolCallError::Store(StoreError::BoardTransition(
            BoardTransitionError::SubtaskTrackInherited {
                task_id: Some(task_id),
                parent_task_id,
                parent_track: TaskTrack::Orchestrated,
            }
        ))) if task_id.as_i64() == matching_create.id && parent_task_id == fixture.orch_parent_id
    ));

    Ok(())
}

#[tokio::test]
async fn mcp_reparent_and_top_level_track_change_without_set_track_permission()
-> Result<(), TrackMcpTestError> {
    let fixture = setup_track_fixture("beamshift-mcp-reparent-no-set")?;
    assert!(fixture.dir.path.is_dir());
    let editor = editor_without_set_track(&fixture.project_id);

    let manual_top = fixture.store.create_task(
        &NewTask {
            project_id: fixture.project_id.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Manual Top"),
            description: String::new(),
            status: Some(TaskStatus::Ready),
            track: Some(TaskTrack::Manual),
            task_type: None,
        },
        None,
    )?;

    let top_track_change = handle_update_task(
        &fixture.store,
        &editor,
        Some(json!({
            "task_id": manual_top.id.as_i64(),
            "track": "orchestrated"
        })),
    )
    .await;
    assert!(matches!(
        top_track_change,
        Err(ToolCallError::Store(StoreError::TaskWriteRefused(
            TaskWriteRefusal::TrackChangeNotAllowed {
                id,
                from: TaskTrack::Manual,
                to: TaskTrack::Orchestrated,
            }
        ))) if id == manual_top.id.as_i64()
    ));

    let reparent_track_change = handle_update_task(
        &fixture.store,
        &editor,
        Some(json!({
            "task_id": manual_top.id.as_i64(),
            "parent_task_id": fixture.orch_parent_id.as_i64()
        })),
    )
    .await;
    assert!(matches!(
        reparent_track_change,
        Err(ToolCallError::Store(StoreError::TaskWriteRefused(
            TaskWriteRefusal::TrackChangeNotAllowed {
                id,
                from: TaskTrack::Manual,
                to: TaskTrack::Orchestrated,
            }
        ))) if id == manual_top.id.as_i64()
    ));

    let same_track_reparent: TaskPayload = decode_typed_payload(
        handle_update_task(
            &fixture.store,
            &editor,
            Some(json!({
                "task_id": manual_top.id.as_i64(),
                "parent_task_id": fixture.manual_parent_id.as_i64()
            })),
        )
        .await?,
    )?;
    assert_eq!(same_track_reparent.track, "manual");

    Ok(())
}

async fn call_board_tool_ok<T: serde::de::DeserializeOwned>(
    store: &Arc<SqliteStore>,
    dir: &TempDirGuard,
    actor: &McpPrincipal,
    name: &str,
    arguments: serde_json::Value,
) -> Result<T, TrackMcpTestError> {
    let ToolInvocation::Result(result) =
        call_tool_with_test_ctx(store, &dir.path, actor, name, Some(arguments)).await
    else {
        return Err(TrackMcpTestError::MissingTextContent);
    };
    decode_typed_payload(result)
}

async fn call_board_tool_error(
    store: &Arc<SqliteStore>,
    dir: &TempDirGuard,
    actor: &McpPrincipal,
    name: &str,
    arguments: serde_json::Value,
) -> Result<String, TrackMcpTestError> {
    let ToolInvocation::Result(result) =
        call_tool_with_test_ctx(store, &dir.path, actor, name, Some(arguments)).await
    else {
        return Err(TrackMcpTestError::MissingTextContent);
    };
    assert_eq!(result.is_error, Some(true));
    let Some(ToolContent::Text { text }) = result.content.into_iter().next() else {
        return Err(TrackMcpTestError::MissingTextContent);
    };
    Ok(text)
}

#[tokio::test]
async fn task_relation_tools_enforce_role_visibility_and_schema() -> Result<(), TrackMcpTestError> {
    let fixture = setup_track_fixture("beamshift-mcp-rel-vis")?;
    let expected_kinds: Vec<&str> = TaskRelationKind::ALL
        .iter()
        .map(|kind| kind.as_str())
        .collect();

    for (role, expects_visible) in [
        (McpRole::ProjectManager, true),
        (McpRole::ManualSession, false),
        (McpRole::OrchestratedAgent, false),
    ] {
        let actor = principal(&fixture.project_id, role);
        assert_eq!(
            BoardTool::CreateTaskRelation.is_visible_to(&actor),
            expects_visible
        );
        assert_eq!(
            BoardTool::DeleteTaskRelation.is_visible_to(&actor),
            expects_visible
        );
        let tools = list_tools(&actor);
        let create_tool = tools
            .iter()
            .find(|tool| tool.name == BoardTool::CreateTaskRelation.as_str());
        let delete_tool = tools
            .iter()
            .find(|tool| tool.name == BoardTool::DeleteTaskRelation.as_str());
        assert_eq!(create_tool.is_some(), expects_visible);
        assert_eq!(delete_tool.is_some(), expects_visible);
        if let Some(def) = create_tool {
            let schema: CreateRelationSchema = serde_json::from_value(def.input_schema.clone())?;
            assert_eq!(schema.properties.kind.allowed, expected_kinds);
        }
    }

    for role in [McpRole::ManualSession, McpRole::OrchestratedAgent] {
        let actor = principal(&fixture.project_id, role);
        let create_denied = call_board_tool_error(
            &fixture.store,
            &fixture.dir,
            &actor,
            BoardTool::CreateTaskRelation.as_str(),
            json!({
                "from_task_id": fixture.orch_parent_id.as_i64(),
                "to_task_id": fixture.manual_parent_id.as_i64(),
                "kind": TaskRelationKind::DependsOn.as_str()
            }),
        )
        .await?;
        assert!(create_denied.contains("Permission denied"));

        let delete_denied = call_board_tool_error(
            &fixture.store,
            &fixture.dir,
            &actor,
            BoardTool::DeleteTaskRelation.as_str(),
            json!({ "relation_id": 1 }),
        )
        .await?;
        assert!(delete_denied.contains("Permission denied"));
    }

    Ok(())
}

#[tokio::test]
async fn task_relation_tools_round_trip_all_kinds() -> Result<(), TrackMcpTestError> {
    let fixture = setup_track_fixture("beamshift-mcp-rel-rt")?;
    let pm = principal(&fixture.project_id, McpRole::ProjectManager);
    let task_a = fixture.orch_parent_id;
    let task_b = fixture.manual_parent_id;

    for &kind in TaskRelationKind::ALL {
        let created: RelationPayload = call_board_tool_ok(
            &fixture.store,
            &fixture.dir,
            &pm,
            BoardTool::CreateTaskRelation.as_str(),
            json!({
                "from_task_id": task_a.as_i64(),
                "to_task_id": task_b.as_i64(),
                "kind": kind.as_str()
            }),
        )
        .await?;
        assert_eq!(created.kind, kind.as_str());
        assert_eq!(created.from_task_id, task_a.as_i64());
        assert_eq!(created.from_task_key, task_a.display_key());
        assert_eq!(created.to_task_id, task_b.as_i64());
        assert_eq!(created.to_task_key, task_b.display_key());

        let detail: TaskDetailPayload = call_board_tool_ok(
            &fixture.store,
            &fixture.dir,
            &pm,
            BoardTool::GetTask.as_str(),
            json!({ "task_id": task_a.as_i64() }),
        )
        .await?;
        assert!(detail.relations.iter().any(|rel| {
            rel.id == created.id
                && rel.kind == kind.as_str()
                && rel.from_task_key == task_a.display_key()
                && rel.to_task_key == task_b.display_key()
        }));

        let deleted: RelationPayload = call_board_tool_ok(
            &fixture.store,
            &fixture.dir,
            &pm,
            BoardTool::DeleteTaskRelation.as_str(),
            json!({ "relation_id": created.id }),
        )
        .await?;
        assert_eq!(deleted.id, created.id);
        assert_eq!(deleted.from_task_id, task_a.as_i64());
        assert_eq!(deleted.from_task_key, task_a.display_key());
        assert_eq!(deleted.to_task_id, task_b.as_i64());
        assert_eq!(deleted.to_task_key, task_b.display_key());
        assert_eq!(deleted.kind, kind.as_str());

        let after: TaskDetailPayload = call_board_tool_ok(
            &fixture.store,
            &fixture.dir,
            &pm,
            BoardTool::GetTask.as_str(),
            json!({ "task_id": task_a.as_i64() }),
        )
        .await?;
        assert!(!after.relations.iter().any(|rel| rel.id == created.id));
    }

    Ok(())
}

#[tokio::test]
async fn task_relation_tools_return_derived_subtask_keys() -> Result<(), TrackMcpTestError> {
    let fixture = setup_track_fixture("beamshift-mcp-rel-subkey")?;
    let pm = principal(&fixture.project_id, McpRole::ProjectManager);
    let task_a = fixture.orch_parent_id;
    let task_b = fixture.manual_parent_id;

    let subtask = fixture.store.create_task(
        &NewTask {
            project_id: fixture.project_id.clone(),
            parent_task_id: Some(task_a),
            milestone_id: None,
            title: String::from("Orch Subtask"),
            description: String::new(),
            status: None,
            track: None,
            task_type: None,
        },
        None,
    )?;
    let expected_subtask_key = TaskId::subtask_key(task_a, 1);

    let sub_created: RelationPayload = call_board_tool_ok(
        &fixture.store,
        &fixture.dir,
        &pm,
        BoardTool::CreateTaskRelation.as_str(),
        json!({
            "from_task_id": subtask.id.as_i64(),
            "to_task_id": task_b.as_i64(),
            "kind": TaskRelationKind::DependsOn.as_str()
        }),
    )
    .await?;
    assert_eq!(sub_created.from_task_id, subtask.id.as_i64());
    assert_eq!(sub_created.from_task_key, expected_subtask_key);
    assert_eq!(sub_created.to_task_id, task_b.as_i64());
    assert_eq!(sub_created.to_task_key, task_b.display_key());

    let sub_detail: TaskDetailPayload = call_board_tool_ok(
        &fixture.store,
        &fixture.dir,
        &pm,
        BoardTool::GetTask.as_str(),
        json!({ "task_id": subtask.id.as_i64() }),
    )
    .await?;
    assert!(sub_detail.relations.iter().any(|rel| {
        rel.id == sub_created.id
            && rel.from_task_key == expected_subtask_key
            && rel.to_task_key == task_b.display_key()
    }));

    let sub_deleted: RelationPayload = call_board_tool_ok(
        &fixture.store,
        &fixture.dir,
        &pm,
        BoardTool::DeleteTaskRelation.as_str(),
        json!({ "relation_id": sub_created.id }),
    )
    .await?;
    assert_eq!(sub_deleted.id, sub_created.id);
    assert_eq!(sub_deleted.from_task_id, subtask.id.as_i64());
    assert_eq!(sub_deleted.from_task_key, expected_subtask_key);
    assert_eq!(sub_deleted.to_task_id, task_b.as_i64());
    assert_eq!(sub_deleted.to_task_key, task_b.display_key());
    assert_eq!(sub_deleted.kind, TaskRelationKind::DependsOn.as_str());

    Ok(())
}

#[tokio::test]
async fn task_relation_tools_reject_missing_and_cross_project_delete()
-> Result<(), TrackMcpTestError> {
    let fixture = setup_track_fixture("beamshift-mcp-rel-del")?;
    let pm = principal(&fixture.project_id, McpRole::ProjectManager);

    let other_project_id = ProjectId::new("proj-mcp-rel-other");
    let other_project = fixture.store.create_project(&NewProject {
        id: other_project_id.clone(),
        name: String::from("Other Project"),
        root_path: fixture
            .dir
            .path
            .join("other")
            .to_string_lossy()
            .into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(other_project.id, other_project_id);
    let other_1 = fixture.store.create_task(
        &NewTask {
            project_id: other_project_id.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Other 1"),
            description: String::new(),
            status: Some(TaskStatus::Ready),
            track: Some(TaskTrack::Manual),
            task_type: None,
        },
        None,
    )?;
    let other_2 = fixture.store.create_task(
        &NewTask {
            project_id: other_project_id.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Other 2"),
            description: String::new(),
            status: Some(TaskStatus::Ready),
            track: Some(TaskTrack::Manual),
            task_type: None,
        },
        None,
    )?;
    let other_rel = fixture.store.create_task_relation(
        &NewTaskRelation {
            project_id: other_project_id.clone(),
            from_task_id: other_1.id,
            to_task_id: other_2.id,
            kind: TaskRelationKind::DependsOn,
        },
        None,
    )?;

    let missing_err = call_board_tool_error(
        &fixture.store,
        &fixture.dir,
        &pm,
        BoardTool::DeleteTaskRelation.as_str(),
        json!({ "relation_id": 999_999 }),
    )
    .await?;
    assert_eq!(missing_err, "Task relation not found.");

    let cross_project_err = call_board_tool_error(
        &fixture.store,
        &fixture.dir,
        &pm,
        BoardTool::DeleteTaskRelation.as_str(),
        json!({ "relation_id": other_rel.id.as_i64() }),
    )
    .await?;
    assert_eq!(cross_project_err, "Task relation not found.");
    assert!(
        fixture
            .store
            .load_board(&other_project_id)?
            .task_relations
            .iter()
            .any(|rel| rel.id == other_rel.id)
    );

    Ok(())
}

#[tokio::test]
async fn task_relation_tools_report_self_duplicate_and_cycle_errors()
-> Result<(), TrackMcpTestError> {
    let fixture = setup_track_fixture("beamshift-mcp-rel-err")?;
    let pm = principal(&fixture.project_id, McpRole::ProjectManager);
    let task_a = fixture.orch_parent_id;
    let task_b = fixture.manual_parent_id;
    let task_c = fixture.store.create_task(
        &NewTask {
            project_id: fixture.project_id.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Task C"),
            description: String::new(),
            status: Some(TaskStatus::Ready),
            track: Some(TaskTrack::Manual),
            task_type: None,
        },
        None,
    )?;

    let self_err = call_board_tool_error(
        &fixture.store,
        &fixture.dir,
        &pm,
        BoardTool::CreateTaskRelation.as_str(),
        json!({
            "from_task_id": task_a.as_i64(),
            "to_task_id": task_a.as_i64(),
            "kind": TaskRelationKind::RelatedTo.as_str()
        }),
    )
    .await?;
    assert!(self_err.contains("cannot be related to itself"));

    let invalid_kind_err = call_board_tool_error(
        &fixture.store,
        &fixture.dir,
        &pm,
        BoardTool::CreateTaskRelation.as_str(),
        json!({
            "from_task_id": task_a.as_i64(),
            "to_task_id": task_b.as_i64(),
            "kind": "blocks"
        }),
    )
    .await?;
    assert!(invalid_kind_err.contains("unknown task relation kind"));

    let dep_ab: RelationPayload = call_board_tool_ok(
        &fixture.store,
        &fixture.dir,
        &pm,
        BoardTool::CreateTaskRelation.as_str(),
        json!({
            "from_task_id": task_a.as_i64(),
            "to_task_id": task_b.as_i64(),
            "kind": TaskRelationKind::DependsOn.as_str()
        }),
    )
    .await?;
    assert!(dep_ab.id > 0);

    let dup_err = call_board_tool_error(
        &fixture.store,
        &fixture.dir,
        &pm,
        BoardTool::CreateTaskRelation.as_str(),
        json!({
            "from_task_id": task_a.as_i64(),
            "to_task_id": task_b.as_i64(),
            "kind": TaskRelationKind::DependsOn.as_str()
        }),
    )
    .await?;
    assert!(dup_err.contains("relation already exists"));

    let dep_bc: RelationPayload = call_board_tool_ok(
        &fixture.store,
        &fixture.dir,
        &pm,
        BoardTool::CreateTaskRelation.as_str(),
        json!({
            "from_task_id": task_b.as_i64(),
            "to_task_id": task_c.id.as_i64(),
            "kind": TaskRelationKind::DependsOn.as_str()
        }),
    )
    .await?;
    assert!(dep_bc.id > 0);

    let cycle_err = call_board_tool_error(
        &fixture.store,
        &fixture.dir,
        &pm,
        BoardTool::CreateTaskRelation.as_str(),
        json!({
            "from_task_id": task_c.id.as_i64(),
            "to_task_id": task_a.as_i64(),
            "kind": TaskRelationKind::DependsOn.as_str()
        }),
    )
    .await?;
    assert!(cycle_err.contains("already waits on"));

    Ok(())
}

#[tokio::test]
async fn task_relation_tools_refuse_cross_track_endpoints_for_restricted_principal()
-> Result<(), TrackMcpTestError> {
    let fixture = setup_track_fixture("beamshift-mcp-rel-track")?;
    let mut manual_only = principal(&fixture.project_id, McpRole::ProjectManager);
    manual_only.allowed_tracks = BTreeSet::from([TaskTrack::Manual]);

    let orch_sub = fixture.store.create_task(
        &NewTask {
            project_id: fixture.project_id.clone(),
            parent_task_id: Some(fixture.orch_parent_id),
            milestone_id: None,
            title: String::from("Orch Sub"),
            description: String::new(),
            status: None,
            track: None,
            task_type: None,
        },
        None,
    )?;

    let create_refused = call_board_tool_error(
        &fixture.store,
        &fixture.dir,
        &manual_only,
        BoardTool::CreateTaskRelation.as_str(),
        json!({
            "from_task_id": fixture.manual_parent_id.as_i64(),
            "to_task_id": orch_sub.id.as_i64(),
            "kind": TaskRelationKind::DependsOn.as_str()
        }),
    )
    .await?;
    assert!(create_refused.contains("orchestrated"));

    let existing = fixture.store.create_task_relation(
        &NewTaskRelation {
            project_id: fixture.project_id.clone(),
            from_task_id: fixture.manual_parent_id,
            to_task_id: orch_sub.id,
            kind: TaskRelationKind::RelatedTo,
        },
        None,
    )?;

    let delete_refused = call_board_tool_error(
        &fixture.store,
        &fixture.dir,
        &manual_only,
        BoardTool::DeleteTaskRelation.as_str(),
        json!({ "relation_id": existing.id.as_i64() }),
    )
    .await?;
    assert!(delete_refused.contains("orchestrated"));

    Ok(())
}

#[derive(Deserialize)]
struct TaskCommentDetailPayload {
    id: i64,
    blocks: Vec<CommentBlockDetailPayload>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum CommentBlockDetailPayload {
    Text {
        content: String,
    },
    Attachment {
        id: String,
        filename: String,
        media_type: String,
        size_bytes: u64,
    },
}

#[derive(Deserialize)]
struct TaskDetailWithCommentsPayload {
    comments: Option<Vec<TaskCommentDetailPayload>>,
}

#[derive(Deserialize)]
struct AttachmentTextPayload {
    id: String,
    filename: String,
    media_type: String,
    size_bytes: u64,
    truncated: bool,
    content: String,
}

#[derive(Deserialize)]
struct AttachmentMetaPayload {
    id: String,
    filename: String,
    media_type: String,
    size_bytes: u64,
    reason: String,
}

struct McpAttachmentFixture {
    dir: TempDirGuard,
    store: Arc<SqliteStore>,
    project_id: ProjectId,
    other_project_id: ProjectId,
    orch_parent_id: TaskId,
    sub_task_id: TaskId,
    comment_id: i64,
    png_id: String,
    png_bytes: &'static [u8],
    avif_id: String,
    txt_id: String,
    txt_len: u64,
    pdf_id: String,
    big_png_id: String,
    other_task_att_id: String,
}

fn write_mcp_attachment_files(
    dir: &std::path::Path,
    project_id: &ProjectId,
    png_bytes: &[u8],
) -> Result<u64, std::io::Error> {
    let att_dir = dir.join("board/attachments").join(project_id.as_str());
    fs::create_dir_all(&att_dir)?;
    fs::write(att_dir.join("shot.png"), png_bytes)?;
    fs::write(
        att_dir.join("hero.avif"),
        b"\x00\x00\x00\x18ftypavif\x00\x00\x00\x00mif1avif",
    )?;
    let long_text = format!("header\n{}", "a".repeat(300 * 1024));
    let txt_len = u64::try_from(long_text.len()).unwrap_or(0);
    fs::write(att_dir.join("log.txt"), long_text.as_bytes())?;
    fs::write(att_dir.join("spec.pdf"), b"%PDF-1.7\n%binary\n")?;
    let mut big = fs::File::create(att_dir.join("huge.png"))?;
    std::io::Write::write_all(&mut big, b"\x89PNG\r\n\x1a\n")?;
    big.set_len(12 * 1024 * 1024)?;
    fs::write(att_dir.join("manual.png"), png_bytes)?;
    Ok(txt_len)
}

fn seed_mcp_attachment_tasks(
    store: &SqliteStore,
    project_id: &ProjectId,
) -> Result<(TaskId, TaskId, TaskId), StoreError> {
    let orch_parent_id = store
        .create_task(
            &NewTask {
                project_id: project_id.clone(),
                parent_task_id: None,
                milestone_id: None,
                title: String::from("Orch Parent"),
                description: String::new(),
                status: Some(TaskStatus::InProgress),
                track: Some(TaskTrack::Orchestrated),
                task_type: None,
            },
            None,
        )?
        .id;
    let manual_parent_id = store
        .create_task(
            &NewTask {
                project_id: project_id.clone(),
                parent_task_id: None,
                milestone_id: None,
                title: String::from("Manual Parent"),
                description: String::new(),
                status: Some(TaskStatus::InProgress),
                track: Some(TaskTrack::Manual),
                task_type: None,
            },
            None,
        )?
        .id;
    let sub_task_id = store
        .create_task(
            &NewTask {
                project_id: project_id.clone(),
                parent_task_id: Some(orch_parent_id),
                milestone_id: None,
                title: String::from("Orch Sub"),
                description: String::new(),
                status: None,
                track: None,
                task_type: None,
            },
            None,
        )?
        .id;
    Ok((orch_parent_id, manual_parent_id, sub_task_id))
}

fn seed_mcp_attachment_fixture() -> Result<McpAttachmentFixture, TrackMcpTestError> {
    let dir = TempDirGuard::new("beamshift-mcp-attachments")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let project_id = ProjectId::new(Uuid::new_v4().to_string());
    let other_project_id = ProjectId::new(Uuid::new_v4().to_string());
    for (pid, name) in [(&project_id, "Main"), (&other_project_id, "Other")] {
        drop(store.create_project(&NewProject {
            id: pid.clone(),
            name: name.to_owned(),
            root_path: dir.path.join(name).to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?);
    }
    let (orch_parent_id, manual_parent_id, sub_task_id) =
        seed_mcp_attachment_tasks(&store, &project_id)?;

    let png_id = Uuid::new_v4().to_string();
    let avif_id = Uuid::new_v4().to_string();
    let txt_id = Uuid::new_v4().to_string();
    let pdf_id = Uuid::new_v4().to_string();
    let big_png_id = Uuid::new_v4().to_string();
    let other_task_att_id = Uuid::new_v4().to_string();
    let png_bytes: &'static [u8] = b"\x89PNG\r\n\x1a\nmcp-image-data";
    let txt_len = write_mcp_attachment_files(&dir.path, &project_id, png_bytes)?;

    let comment_input = NewTaskComment::from_parts(
        None,
        BoardAuthor::user(),
        Some(String::from("Check these files")),
        vec![
            stored_att_entry(&png_id, "shot.png", "image/png", png_bytes.len()),
            stored_att_entry(&avif_id, "hero.avif", "image/avif", 24),
            stored_att_entry(
                &txt_id,
                "log.txt",
                "text/plain",
                usize::try_from(txt_len).unwrap_or(0),
            ),
            stored_att_entry(&pdf_id, "spec.pdf", "application/pdf", 17),
            stored_att_entry(&big_png_id, "huge.png", "image/png", 12 * 1024 * 1024),
        ],
    )
    .map_err(ToolCallError::Comment)?;
    let created = store.create_task_comment(sub_task_id, &comment_input, None)?;

    let manual_comment = NewTaskComment::from_parts(
        None,
        BoardAuthor::user(),
        None,
        vec![stored_att_entry(
            &other_task_att_id,
            "manual.png",
            "image/png",
            png_bytes.len(),
        )],
    )
    .map_err(ToolCallError::Comment)?;
    drop(store.create_task_comment(manual_parent_id, &manual_comment, None)?);

    Ok(McpAttachmentFixture {
        dir,
        store,
        project_id,
        other_project_id,
        orch_parent_id,
        sub_task_id,
        comment_id: created.id.as_i64(),
        png_id,
        png_bytes,
        avif_id,
        txt_id,
        txt_len,
        pdf_id,
        big_png_id,
        other_task_att_id,
    })
}

fn stored_att_entry(
    id: &str,
    name: &str,
    media_type: &str,
    size_bytes: usize,
) -> (CommentAttachmentId, StoredAttachment) {
    (
        CommentAttachmentId::new(id),
        StoredAttachment {
            storage_name: name.to_owned(),
            display_name: name.to_owned(),
            media_type: media_type.to_owned(),
            size_bytes: u64::try_from(size_bytes).unwrap_or(0),
        },
    )
}

#[tokio::test]
async fn board_get_task_returns_ordered_blocks_and_get_attachment_returns_typed_content()
-> Result<(), TrackMcpTestError> {
    let fx = seed_mcp_attachment_fixture()?;
    let pm = principal(&fx.project_id, McpRole::ProjectManager);

    let detail: TaskDetailWithCommentsPayload = call_board_tool_ok(
        &fx.store,
        &fx.dir,
        &pm,
        BoardTool::GetTask.as_str(),
        json!({ "task_id": fx.sub_task_id.as_i64() }),
    )
    .await?;
    let comments = detail
        .comments
        .ok_or(TrackMcpTestError::MissingTextContent)?;
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0].id, fx.comment_id);
    assert_eq!(comments[0].blocks.len(), 6);
    assert!(matches!(
        &comments[0].blocks[0],
        CommentBlockDetailPayload::Attachment { id, filename, media_type, size_bytes }
            if *id == fx.png_id
                && filename == "shot.png"
                && media_type == "image/png"
                && *size_bytes == u64::try_from(fx.png_bytes.len()).unwrap_or(0)
    ));
    assert!(matches!(
        &comments[0].blocks[5],
        CommentBlockDetailPayload::Text { content } if content == "Check these files"
    ));

    let ToolInvocation::Result(img_result) = call_tool_with_test_ctx(
        &fx.store,
        &fx.dir.path,
        &pm,
        BoardTool::GetAttachment.as_str(),
        Some(json!({ "attachment_id": fx.png_id })),
    )
    .await
    else {
        return Err(TrackMcpTestError::MissingTextContent);
    };
    assert_eq!(img_result.is_error, None);
    assert_eq!(img_result.content.len(), 2);
    assert!(matches!(
        &img_result.content[1],
        ToolContent::Image { data, mime_type }
            if mime_type == "image/png" && *data == BASE64_STANDARD.encode(fx.png_bytes)
    ));

    let txt_payload: AttachmentTextPayload = call_board_tool_ok(
        &fx.store,
        &fx.dir,
        &pm,
        BoardTool::GetAttachment.as_str(),
        json!({ "attachment_id": fx.txt_id }),
    )
    .await?;
    assert_eq!(txt_payload.id, fx.txt_id);
    assert_eq!(txt_payload.filename, "log.txt");
    assert_eq!(txt_payload.media_type, "text/plain");
    assert_eq!(txt_payload.size_bytes, fx.txt_len);
    assert!(txt_payload.truncated);
    assert!(txt_payload.content.starts_with("header\n"));
    assert_eq!(txt_payload.content.len(), 256 * 1024);

    let pdf_payload: AttachmentMetaPayload = call_board_tool_ok(
        &fx.store,
        &fx.dir,
        &pm,
        BoardTool::GetAttachment.as_str(),
        json!({ "attachment_id": fx.pdf_id }),
    )
    .await?;
    assert_eq!(pdf_payload.id, fx.pdf_id);
    assert_eq!(pdf_payload.filename, "spec.pdf");
    assert_eq!(pdf_payload.media_type, "application/pdf");
    assert_eq!(pdf_payload.size_bytes, 17);
    assert_eq!(pdf_payload.reason, "binary_not_inlineable");

    let oversized_payload: AttachmentMetaPayload = call_board_tool_ok(
        &fx.store,
        &fx.dir,
        &pm,
        BoardTool::GetAttachment.as_str(),
        json!({ "attachment_id": fx.big_png_id }),
    )
    .await?;
    assert_eq!(oversized_payload.id, fx.big_png_id);
    assert_eq!(oversized_payload.filename, "huge.png");
    assert_eq!(oversized_payload.media_type, "image/png");
    assert_eq!(oversized_payload.size_bytes, 12 * 1024 * 1024);
    assert_eq!(oversized_payload.reason, "oversized");
    Ok(())
}

#[tokio::test]
async fn board_get_attachment_returns_metadata_for_avif_images() -> Result<(), TrackMcpTestError> {
    let fx = seed_mcp_attachment_fixture()?;
    let pm = principal(&fx.project_id, McpRole::ProjectManager);
    let avif_payload: AttachmentMetaPayload = call_board_tool_ok(
        &fx.store,
        &fx.dir,
        &pm,
        BoardTool::GetAttachment.as_str(),
        json!({ "attachment_id": fx.avif_id }),
    )
    .await?;
    assert_eq!(avif_payload.id, fx.avif_id);
    assert_eq!(avif_payload.filename, "hero.avif");
    assert_eq!(avif_payload.media_type, "image/avif");
    assert_eq!(avif_payload.size_bytes, 24);
    assert_eq!(avif_payload.reason, "binary_not_inlineable");
    Ok(())
}

#[tokio::test]
async fn board_get_attachment_requires_comments_read_permission() -> Result<(), TrackMcpTestError> {
    let fx = seed_mcp_attachment_fixture()?;
    let mut no_comments = principal(&fx.project_id, McpRole::ProjectManager);
    assert!(
        no_comments
            .permissions
            .remove(&McpPermission::BoardCommentsRead)
    );
    assert!(no_comments.has_permission(McpPermission::BoardTasksRead));
    assert!(!BoardTool::GetAttachment.is_visible_to(&no_comments));
    assert!(
        !list_tools(&no_comments)
            .iter()
            .any(|tool| tool.name == BoardTool::GetAttachment.as_str())
    );

    let denied = call_board_tool_error(
        &fx.store,
        &fx.dir,
        &no_comments,
        BoardTool::GetAttachment.as_str(),
        json!({ "attachment_id": fx.png_id }),
    )
    .await?;
    assert!(denied.contains("Permission denied"));

    let direct = handle_get_attachment(
        &fx.store,
        &fx.dir.path,
        &no_comments,
        Some(json!({ "attachment_id": fx.png_id })),
    )
    .await;
    assert!(matches!(
        direct,
        Err(ToolCallError::MissingPermission(
            McpPermission::BoardCommentsRead
        ))
    ));
    Ok(())
}

#[tokio::test]
async fn board_get_attachment_enforces_project_and_task_scope() -> Result<(), TrackMcpTestError> {
    let fx = seed_mcp_attachment_fixture()?;
    let other_pm = principal(&fx.other_project_id, McpRole::ProjectManager);
    let cross_project_err = call_board_tool_error(
        &fx.store,
        &fx.dir,
        &other_pm,
        BoardTool::GetAttachment.as_str(),
        json!({ "attachment_id": fx.png_id }),
    )
    .await?;
    assert!(cross_project_err.contains("Attachment not found"));

    let scoped_agent =
        principal(&fx.project_id, McpRole::OrchestratedAgent).with_scoped_task(fx.orch_parent_id);
    let scoped_ok = call_tool_with_test_ctx(
        &fx.store,
        &fx.dir.path,
        &scoped_agent,
        BoardTool::GetAttachment.as_str(),
        Some(json!({ "attachment_id": fx.png_id })),
    )
    .await;
    assert!(matches!(
        scoped_ok,
        ToolInvocation::Result(CallToolResult { is_error: None, .. })
    ));

    let scoped_blocked = call_board_tool_error(
        &fx.store,
        &fx.dir,
        &scoped_agent,
        BoardTool::GetAttachment.as_str(),
        json!({ "attachment_id": fx.other_task_att_id }),
    )
    .await?;
    assert!(scoped_blocked.contains("Attachment not found"));
    Ok(())
}

#[derive(Deserialize)]
struct TaskTypeMutationPayload {
    id: i64,
    task_type: String,
}

#[derive(Deserialize)]
struct TaskTypeSubtaskPayload {
    task_type: String,
}

#[derive(Deserialize)]
struct TaskTypeDetailPayload {
    task_type: String,
    subtasks: Vec<TaskTypeSubtaskPayload>,
}

#[derive(Deserialize)]
struct TaskTypeOverviewItem {
    id: i64,
    task_type: String,
    parent_task_id: Option<i64>,
    milestone_id: Option<i64>,
    status: String,
    track: String,
}

#[derive(Deserialize)]
struct TaskTypeOverviewPayload {
    tasks: Vec<TaskTypeOverviewItem>,
}

#[derive(Deserialize)]
struct TaskTypeMilestonePayload {
    id: i64,
}

#[tokio::test]
async fn mcp_board_tools_support_task_type_create_update_get_and_overview_filter()
-> Result<(), TrackMcpTestError> {
    let dir = TempDirGuard::new("beamshift-mcp-task-type")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let project_id = ProjectId::new("proj-mcp-types");
    drop(store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("MCP Types"),
        root_path: dir.path.join("repo").to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?);
    let pm = principal(&project_id, McpRole::ProjectManager);

    let created_default: TaskTypeMutationPayload = call_board_tool_ok(
        &store,
        &dir,
        &pm,
        BoardTool::CreateTask.as_str(),
        json!({ "title": "Default typed task" }),
    )
    .await?;
    assert_eq!(created_default.task_type, "todo");

    let created_bug: TaskTypeMutationPayload = call_board_tool_ok(
        &store,
        &dir,
        &pm,
        BoardTool::CreateTask.as_str(),
        json!({
            "title": "Crash on reconnect",
            "task_type": "bug"
        }),
    )
    .await?;
    assert_eq!(created_bug.task_type, "bug");

    let created_sub: TaskTypeMutationPayload = call_board_tool_ok(
        &store,
        &dir,
        &pm,
        BoardTool::CreateTask.as_str(),
        json!({
            "title": "Investigate root cause",
            "parent_task_id": created_bug.id,
            "task_type": "research"
        }),
    )
    .await?;
    assert_eq!(created_sub.task_type, "research");

    let updated: TaskTypeMutationPayload = call_board_tool_ok(
        &store,
        &dir,
        &pm,
        BoardTool::UpdateTask.as_str(),
        json!({
            "task_id": created_default.id,
            "task_type": "chore"
        }),
    )
    .await?;
    assert_eq!(updated.task_type, "chore");

    let detail: TaskTypeDetailPayload = call_board_tool_ok(
        &store,
        &dir,
        &pm,
        BoardTool::GetTask.as_str(),
        json!({ "task_id": created_bug.id }),
    )
    .await?;
    assert_eq!(detail.task_type, "bug");
    assert_eq!(detail.subtasks.len(), 1);
    assert_eq!(detail.subtasks[0].task_type, "research");

    assert_overview_task_type_filters(&store, &dir, &pm, created_bug.id, created_sub.id).await?;
    assert_combined_overview_task_type_filters(&store, &dir, &pm).await?;
    Ok(())
}

async fn assert_overview_task_type_filters(
    store: &Arc<SqliteStore>,
    dir: &TempDirGuard,
    pm: &McpPrincipal,
    bug_id: i64,
    sub_id: i64,
) -> Result<(), TrackMcpTestError> {
    let bug_overview: TaskTypeOverviewPayload = call_board_tool_ok(
        store,
        dir,
        pm,
        BoardTool::GetOverview.as_str(),
        json!({ "task_type": "bug" }),
    )
    .await?;
    assert_eq!(bug_overview.tasks.len(), 1);
    assert_eq!(bug_overview.tasks[0].id, bug_id);
    assert_eq!(bug_overview.tasks[0].task_type, "bug");

    let subtask_overview: TaskTypeOverviewPayload = call_board_tool_ok(
        store,
        dir,
        pm,
        BoardTool::GetOverview.as_str(),
        json!({ "task_type": "research" }),
    )
    .await?;
    assert_eq!(subtask_overview.tasks.len(), 1);
    assert_eq!(subtask_overview.tasks[0].id, sub_id);
    assert_eq!(subtask_overview.tasks[0].parent_task_id, Some(bug_id));
    assert_eq!(subtask_overview.tasks[0].task_type, "research");

    let invalid_overview_err =
        handle_get_overview(store, pm, Some(json!({ "task_type": "epic" }))).await;
    assert!(matches!(
        invalid_overview_err,
        Err(ToolCallError::InvalidTaskType(parse_err)) if parse_err.raw == "epic"
    ));
    Ok(())
}

async fn assert_combined_overview_task_type_filters(
    store: &Arc<SqliteStore>,
    dir: &TempDirGuard,
    pm: &McpPrincipal,
) -> Result<(), TrackMcpTestError> {
    let milestone: TaskTypeMilestonePayload = call_board_tool_ok(
        store,
        dir,
        pm,
        BoardTool::CreateMilestone.as_str(),
        json!({ "title": "Reliability" }),
    )
    .await?;
    let milestone_id = beamshift_core::board::MilestoneId::new(milestone.id);
    let matching_bug = store.create_task(
        &NewTask {
            project_id: pm.project_id.clone(),
            parent_task_id: None,
            milestone_id: Some(milestone_id),
            title: String::from("Fix orchestrated timeout"),
            description: String::new(),
            status: Some(TaskStatus::Ready),
            track: Some(TaskTrack::Orchestrated),
            task_type: Some(beamshift_core::board::TaskType::Bug),
        },
        None,
    )?;
    let manual_bug = store.create_task(
        &NewTask {
            project_id: pm.project_id.clone(),
            parent_task_id: None,
            milestone_id: Some(milestone_id),
            title: String::from("Manual ready bug in same milestone"),
            description: String::new(),
            status: Some(TaskStatus::Ready),
            track: Some(TaskTrack::Manual),
            task_type: Some(beamshift_core::board::TaskType::Bug),
        },
        None,
    )?;
    let milestone_chore = store.create_task(
        &NewTask {
            project_id: pm.project_id.clone(),
            parent_task_id: None,
            milestone_id: Some(milestone_id),
            title: String::from("Orchestrated ready chore in same milestone"),
            description: String::new(),
            status: Some(TaskStatus::Ready),
            track: Some(TaskTrack::Orchestrated),
            task_type: Some(beamshift_core::board::TaskType::Chore),
        },
        None,
    )?;
    assert_ne!(manual_bug.id, matching_bug.id);
    assert_ne!(milestone_chore.id, matching_bug.id);

    let combined_overview: TaskTypeOverviewPayload = call_board_tool_ok(
        store,
        dir,
        pm,
        BoardTool::GetOverview.as_str(),
        json!({
            "task_type": "bug",
            "status": "ready",
            "track": "orchestrated",
            "milestone_id": milestone.id
        }),
    )
    .await?;
    assert_eq!(combined_overview.tasks.len(), 1);
    assert_eq!(combined_overview.tasks[0].id, matching_bug.id.as_i64());
    assert_eq!(combined_overview.tasks[0].task_type, "bug");
    assert_eq!(combined_overview.tasks[0].status, "ready");
    assert_eq!(combined_overview.tasks[0].track, "orchestrated");
    assert_eq!(combined_overview.tasks[0].milestone_id, Some(milestone.id));
    Ok(())
}

#[tokio::test]
async fn mcp_board_tools_reject_invalid_task_type_and_enforce_edit_fields_permission()
-> Result<(), TrackMcpTestError> {
    let dir = TempDirGuard::new("beamshift-mcp-task-type-errors")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let project_id = ProjectId::new("proj-mcp-type-err");
    drop(store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("MCP Type Errors"),
        root_path: dir.path.join("repo").to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?);
    let pm = principal(&project_id, McpRole::ProjectManager);
    let created_bug: TaskTypeMutationPayload = call_board_tool_ok(
        &store,
        &dir,
        &pm,
        BoardTool::CreateTask.as_str(),
        json!({
            "title": "Crash on reconnect",
            "task_type": "bug"
        }),
    )
    .await?;

    let invalid_create = call_board_tool_error(
        &store,
        &dir,
        &pm,
        BoardTool::CreateTask.as_str(),
        json!({
            "title": "Invalid type",
            "task_type": "epic"
        }),
    )
    .await?;
    assert!(invalid_create.contains("unknown task type: epic"));

    let invalid_update = call_board_tool_error(
        &store,
        &dir,
        &pm,
        BoardTool::UpdateTask.as_str(),
        json!({
            "task_id": created_bug.id,
            "task_type": "invalid"
        }),
    )
    .await?;
    assert!(invalid_update.contains("unknown task type: invalid"));

    let mut track_only_pm = pm.clone();
    assert!(
        track_only_pm
            .permissions
            .remove(&McpPermission::BoardTasksEditFields)
    );
    let denied_edit = call_board_tool_error(
        &store,
        &dir,
        &track_only_pm,
        BoardTool::UpdateTask.as_str(),
        json!({
            "task_id": created_bug.id,
            "task_type": "feature"
        }),
    )
    .await?;
    assert!(denied_edit.contains("Permission denied"));
    Ok(())
}

fn assert_manual_session_tool_visibility(actor: &McpPrincipal) {
    let hidden = [
        BoardTool::CreateTask,
        BoardTool::UpdateTask,
        BoardTool::CreateTaskRelation,
        BoardTool::DeleteTaskRelation,
        BoardTool::CreateMilestone,
        BoardTool::UpdateMilestone,
    ];
    let kept = [
        BoardTool::MoveTaskStatus,
        BoardTool::ClaimTask,
        BoardTool::ReleaseClaim,
        BoardTool::ForceUnclaimTask,
        BoardTool::AddComment,
        BoardTool::AddEvidence,
        BoardTool::CreateRequest,
    ];
    let visible: BTreeSet<&str> = list_tools(actor).into_iter().map(|t| t.name).collect();
    for tool in hidden {
        assert!(
            !visible.contains(tool.as_str()),
            "unexpected tool {}",
            tool.as_str()
        );
    }
    for tool in kept {
        assert!(
            visible.contains(tool.as_str()),
            "missing tool {}",
            tool.as_str()
        );
    }
}

#[test]
fn manual_session_subjects_hide_task_and_milestone_create_update_tools_while_keeping_session_tools()
-> Result<(), Box<dyn Error>> {
    use beamshift_core::subagent::{SubagentAttenuation, SubagentId};

    let project_id = ProjectId::new("proj-manual-visibility");
    let tab = McpPrincipal::for_role(
        String::from("jti-tab"),
        McpSubject::Tab(TabId::new("tab-1")),
        project_id.clone(),
        McpRole::ManualSession,
        String::from("Tab"),
    );
    let vm = McpPrincipal::for_role(
        String::from("jti-vm"),
        McpSubject::Vm(String::from("vm-1")),
        project_id.clone(),
        McpRole::ManualSession,
        String::from("VM"),
    );
    let coding = McpPrincipal::for_role(
        String::from("jti-coding"),
        McpSubject::CodingConversation(ConversationId::new(11)),
        project_id.clone(),
        McpRole::ManualSession,
        String::from("Session"),
    );
    let spawned_subagent = coding.attenuate_for_subagent(
        String::from("jti-sub"),
        SubagentId::new(22),
        "Worker",
        &SubagentAttenuation::default(),
    )?;

    for actor in [&tab, &vm, &coding, &spawned_subagent] {
        assert_manual_session_tool_visibility(actor);
    }

    let pm = principal(&project_id, McpRole::ProjectManager);
    let pm_visible: BTreeSet<&str> = list_tools(&pm).into_iter().map(|t| t.name).collect();
    for tool in [
        BoardTool::CreateTask,
        BoardTool::UpdateTask,
        BoardTool::CreateTaskRelation,
        BoardTool::DeleteTaskRelation,
        BoardTool::CreateMilestone,
        BoardTool::UpdateMilestone,
    ] {
        assert!(pm_visible.contains(tool.as_str()));
    }
    Ok(())
}

async fn assert_board_create_update_tools_denied(
    store: &Arc<SqliteStore>,
    dir: &TempDirGuard,
    actor: &McpPrincipal,
    task_a: TaskId,
    task_b: TaskId,
    milestone_id: i64,
    relation_id: i64,
) -> Result<(), Box<dyn Error>> {
    for (tool, args) in [
        (BoardTool::CreateTask, json!({ "title": "Denied task" })),
        (
            BoardTool::UpdateTask,
            json!({ "task_id": task_a.as_i64(), "title": "Denied edit" }),
        ),
        (
            BoardTool::CreateTaskRelation,
            json!({
                "from_task_id": task_a.as_i64(),
                "to_task_id": task_b.as_i64(),
                "kind": TaskRelationKind::DependsOn.as_str(),
            }),
        ),
        (
            BoardTool::DeleteTaskRelation,
            json!({ "relation_id": relation_id }),
        ),
        (
            BoardTool::CreateMilestone,
            json!({ "title": "Denied milestone" }),
        ),
        (
            BoardTool::UpdateMilestone,
            json!({ "milestone_id": milestone_id, "title": "Denied rename" }),
        ),
    ] {
        let denied = call_board_tool_error(store, dir, actor, tool.as_str(), args).await?;
        assert!(
            denied.contains("Permission denied"),
            "expected permission denied for {}, got: {denied}",
            tool.as_str()
        );
    }
    Ok(())
}

async fn write_legacy_manual_coding_jwt(
    creds_dir: &std::path::Path,
    keys_dir: &std::path::Path,
    conv_id: ConversationId,
    project_id: &ProjectId,
) -> Result<String, Box<dyn Error>> {
    use beamshift_guest_wire::McpBridgeConfig;
    use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
    use serde::Serialize;

    #[derive(Serialize)]
    struct LegacyManualClaims<'a> {
        iss: &'a str,
        jti: &'a str,
        sub: String,
        project_id: &'a str,
        role: &'a str,
        author_label: &'a str,
        perms: Vec<&'a str>,
        tracks: Vec<&'a str>,
        target_statuses: Vec<&'a str>,
        subtask_target_statuses: Vec<&'a str>,
        subagent_depth: u32,
        iat: i64,
    }

    let key = crate::mcp_auth::load_or_create_signing_key(keys_dir)?;
    let credentials =
        crate::guest_credentials::GuestCredentials::start(creds_dir.to_path_buf()).await?;
    let broker = crate::mcp_auth::McpTokenBroker::new(
        String::from("http://host.internal:8787/mcp"),
        key,
        credentials.handle(),
    );
    let cfg_path = broker
        .provision_coding_conversation(conv_id, project_id, None)
        .await?;
    let mut cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(&cfg_path)?)?;

    let raw_hex = fs::read_to_string(keys_dir.join("mcp-signing-key"))?;
    let (pairs, remainder) = raw_hex.trim().as_bytes().as_chunks::<2>();
    assert!(remainder.is_empty());
    let mut secret = Vec::with_capacity(pairs.len());
    for chunk in pairs {
        secret.push(u8::from_str_radix(std::str::from_utf8(chunk)?, 16)?);
    }
    let claims = LegacyManualClaims {
        iss: "beamshift",
        jti: "jti-legacy-402",
        sub: McpSubject::CodingConversation(conv_id).to_string(),
        project_id: project_id.as_str(),
        role: "manual_session",
        author_label: "Session",
        perms: vec![
            "board:tasks:read",
            "board:tasks:create",
            "board:tasks:edit_fields",
            "board:tasks:move_status",
            "board:tasks:set_track",
            "board:tasks:claim",
            "board:milestones:read",
            "board:milestones:write",
            "board:comments:read",
            "board:comments:create",
            "board:comments:reply",
            "board:evidence:read",
            "board:evidence:write",
            "board:requests:read",
            "board:requests:create",
            "board:drafts:read",
            "subagents:manage",
            "git:read",
            "files:read",
        ],
        tracks: vec!["manual", "orchestrated"],
        target_statuses: vec!["ready", "in_progress", "in_review"],
        subtask_target_statuses: vec!["ready", "in_progress", "in_review", "done"],
        subagent_depth: 0,
        iat: 1_700_000_000,
    };
    let encoded = encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(&secret),
    )?;
    cfg.token = encoded.clone();
    fs::write(&cfg_path, serde_json::to_vec(&cfg)?)?;
    credentials.shutdown().await;
    Ok(encoded)
}

async fn assert_project_manager_board_create_update_works(
    store: &Arc<SqliteStore>,
    dir: &TempDirGuard,
    project_id: &ProjectId,
) -> Result<(), Box<dyn Error>> {
    let pm = principal(project_id, McpRole::ProjectManager);
    let created_ms: serde_json::Value = call_board_tool_ok(
        store,
        dir,
        &pm,
        BoardTool::CreateMilestone.as_str(),
        json!({ "title": "PM Milestone" }),
    )
    .await?;
    let pm_ms_id = created_ms["id"].as_i64().ok_or("missing milestone id")?;
    let updated_ms: serde_json::Value = call_board_tool_ok(
        store,
        dir,
        &pm,
        BoardTool::UpdateMilestone.as_str(),
        json!({ "milestone_id": pm_ms_id, "title": "PM Milestone Updated" }),
    )
    .await?;
    assert_eq!(updated_ms["title"], "PM Milestone Updated");

    let created_task: TaskPayload = call_board_tool_ok(
        store,
        dir,
        &pm,
        BoardTool::CreateTask.as_str(),
        json!({ "title": "PM Task", "milestone_id": pm_ms_id }),
    )
    .await?;
    let updated_task: TaskPayload = call_board_tool_ok(
        store,
        dir,
        &pm,
        BoardTool::UpdateTask.as_str(),
        json!({ "task_id": created_task.id, "title": "PM Task Updated" }),
    )
    .await?;
    assert_eq!(updated_task.id, created_task.id);
    Ok(())
}

#[tokio::test]
async fn manual_session_and_adopted_legacy_jwt_reject_board_create_update_while_pm_retains_access()
-> Result<(), Box<dyn Error>> {
    use beamshift_core::ledger::ConversationKind;

    let (dir, store, project_id) = setup_store("beamshift-mcp-manual-board-perms")?;
    let task_a = create_top_task(
        &store,
        &project_id,
        "Task A",
        TaskStatus::Ready,
        TaskTrack::Manual,
    )?;
    let task_b = create_top_task(
        &store,
        &project_id,
        "Task B",
        TaskStatus::Ready,
        TaskTrack::Manual,
    )?;
    let milestone = store.create_milestone(
        &beamshift_core::board::NewMilestone {
            project_id: project_id.clone(),
            title: String::from("M1"),
            description: String::new(),
        },
        &BoardEventActor::user(),
    )?;
    let relation = store.create_task_relation(
        &NewTaskRelation {
            project_id: project_id.clone(),
            from_task_id: task_a,
            to_task_id: task_b,
            kind: TaskRelationKind::RelatedTo,
        },
        None,
    )?;

    let fresh_manual = McpPrincipal::for_role(
        String::from("jti-fresh-manual"),
        McpSubject::CodingConversation(ConversationId::new(401)),
        project_id.clone(),
        McpRole::ManualSession,
        String::from("Session"),
    );
    assert_board_create_update_tools_denied(
        &store,
        &dir,
        &fresh_manual,
        task_a,
        task_b,
        milestone.id.as_i64(),
        relation.id.as_i64(),
    )
    .await?;

    let creds_dir = dir.path.join("guest-credentials");
    let keys_dir = dir.path.join("keys");
    let conv_id = ConversationId::new(402);
    let legacy_token =
        write_legacy_manual_coding_jwt(&creds_dir, &keys_dir, conv_id, &project_id).await?;
    let reloaded_key = crate::mcp_auth::load_or_create_signing_key(&keys_dir)?;
    let restarted_creds = crate::guest_credentials::GuestCredentials::start(creds_dir).await?;
    let restarted_broker = crate::mcp_auth::McpTokenBroker::new(
        String::from("http://host.internal:8787/mcp"),
        reloaded_key,
        restarted_creds.handle(),
    );
    assert!(
        restarted_broker
            .adopt_conversation(conv_id, &project_id, ConversationKind::Coding)
            .await?
    );
    let adopted = restarted_broker.authenticate(&legacy_token)?;
    assert_manual_session_tool_visibility(&adopted);
    assert_board_create_update_tools_denied(
        &store,
        &dir,
        &adopted,
        task_a,
        task_b,
        milestone.id.as_i64(),
        relation.id.as_i64(),
    )
    .await?;
    let overview: OverviewPayload = call_board_tool_ok(
        &store,
        &dir,
        &adopted,
        BoardTool::GetOverview.as_str(),
        json!({}),
    )
    .await?;
    assert_eq!(overview.tasks.len(), 2);
    let comment: serde_json::Value = call_board_tool_ok(
        &store,
        &dir,
        &adopted,
        BoardTool::AddComment.as_str(),
        json!({ "task_id": task_a.as_i64(), "body": "Still works after upgrade" }),
    )
    .await?;
    assert!(comment["id"].as_i64().is_some());

    assert_project_manager_board_create_update_works(&store, &dir, &project_id).await?;
    restarted_creds.shutdown().await;
    Ok(())
}

fn assert_mcp_creator_conversation(
    payload: &serde_json::Value,
    author_label: &str,
    conv_id: ConversationId,
    kind: &str,
    title: Option<&str>,
    available: bool,
) {
    assert_eq!(payload["created_by"]["author_kind"], "agent");
    assert_eq!(payload["created_by"]["author_label"], author_label);
    let conv = &payload["created_by"]["conversation"];
    assert_eq!(conv["conversation_id"], conv_id.as_i64());
    assert_eq!(conv["kind"], kind);
    match title {
        Some(expected) => assert_eq!(conv["title"], expected),
        None => assert!(conv["title"].is_null()),
    }
    assert_eq!(conv["available"], available);
}

fn setup_mcp_creator_project_and_conversations(
    store: &SqliteStore,
    dir: &TempDirGuard,
) -> Result<(ProjectId, ConversationId, ConversationId), Box<dyn Error>> {
    use beamshift_core::ledger::{
        ConversationKind, TitleSource, TitleWriteGuard, TitleWriteOutcome,
    };

    let repo_dir = dir.path.join("repo");
    fs::create_dir_all(&repo_dir)?;
    let project_id = ProjectId::new("proj-mcp-creator");
    drop(store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("MCP Creator"),
        root_path: repo_dir.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?);
    let pm_conv = store.create_conversation(&project_id)?;
    assert!(matches!(
        store.append_title_block(
            pm_conv.id,
            Some(&project_id),
            "Architecture discussion",
            TitleSource::Manual,
            None,
            TitleWriteGuard::Unconditional,
        )?,
        TitleWriteOutcome::Written(_)
    ));
    let coding_conv =
        store.create_conversation_for_kind(&project_id, ConversationKind::Coding, None)?;
    assert!(matches!(
        store.append_title_block(
            coding_conv.id,
            Some(&project_id),
            "Fix checkout race",
            TitleSource::Manual,
            None,
            TitleWriteGuard::Unconditional,
        )?,
        TitleWriteOutcome::Written(_)
    ));
    Ok((project_id, pm_conv.id, coding_conv.id))
}

fn create_test_subagent_principal(
    store: &SqliteStore,
    project_id: &ProjectId,
    parent_conv_id: ConversationId,
    parent: &McpPrincipal,
    role: &str,
) -> Result<McpPrincipal, Box<dyn Error>> {
    use beamshift_core::HarnessId;
    use beamshift_core::ledger::ReasoningEffort;
    use beamshift_core::subagent::{NewSubagentRun, SubagentAttenuation, SubagentStore};

    let subagent = store.create_subagent(&NewSubagentRun {
        parent_conversation_id: parent_conv_id,
        parent_subagent_id: None,
        project_id: project_id.clone(),
        role: role.to_owned(),
        task_prompt: String::from("Break down tasks"),
        workspace_subdir: String::from("."),
        harness: HarnessId::parse("codex")?,
        model: String::from("gpt-5"),
        reasoning_effort: ReasoningEffort::Medium,
        depth: 1,
        review_link: None,
        invocation: None,
    })?;
    Ok(parent.attenuate_for_subagent(
        String::from("jti-sub"),
        subagent.id,
        role,
        &SubagentAttenuation::default(),
    )?)
}

fn seeded_owner_role_id(
    store: &SqliteStore,
) -> Result<beamshift_core::access::RoleId, Box<dyn Error>> {
    use beamshift_core::access::{AccessStore, SEEDED_OWNER_ROLE_NAME};
    let owner_role = store
        .list_roles()?
        .into_iter()
        .find(|role| role.name == SEEDED_OWNER_ROLE_NAME)
        .ok_or("missing seeded owner role")?;
    Ok(owner_role.id)
}

#[tokio::test]
async fn board_create_task_records_creator_conversation_for_pm_coding_subagent_and_deleted_chat()
-> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-mcp-task-creator")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let (project_id, pm_conv_id, coding_conv_id) =
        setup_mcp_creator_project_and_conversations(&store, &dir)?;
    let owner_role_id = seeded_owner_role_id(&store)?;

    let mut pm_principal = McpPrincipal::for_role(
        String::from("jti-pm"),
        McpSubject::ManagerConversation(pm_conv_id),
        project_id.clone(),
        McpRole::ProjectManager,
        String::from("Project Manager"),
    );
    pm_principal.role_id = Some(owner_role_id);
    let pm_created: serde_json::Value = call_board_tool_ok(
        &store,
        &dir,
        &pm_principal,
        BoardTool::CreateTask.as_str(),
        json!({ "title": "From PM" }),
    )
    .await?;
    let pm_task_id = pm_created["id"].as_i64().ok_or("missing pm task id")?;
    assert_mcp_creator_conversation(
        &pm_created,
        "Project Manager",
        pm_conv_id,
        "manager",
        Some("Architecture discussion"),
        true,
    );

    let subagent_principal = create_test_subagent_principal(
        &store,
        &project_id,
        pm_conv_id,
        &pm_principal,
        "planner-agent",
    )?;
    let sub_created: serde_json::Value = call_board_tool_ok(
        &store,
        &dir,
        &subagent_principal,
        BoardTool::CreateTask.as_str(),
        json!({ "title": "From Subagent" }),
    )
    .await?;
    assert_mcp_creator_conversation(
        &sub_created,
        "planner-agent",
        pm_conv_id,
        "manager",
        Some("Architecture discussion"),
        true,
    );

    let mut coding_principal = McpPrincipal::for_role(
        String::from("jti-coding"),
        McpSubject::CodingConversation(coding_conv_id),
        project_id.clone(),
        McpRole::ProjectManager,
        String::from("Coding Session"),
    );
    coding_principal.role_id = Some(owner_role_id);
    coding_principal
        .permissions
        .extend([McpPermission::BoardTasksCreate]);
    let coding_created: serde_json::Value = call_board_tool_ok(
        &store,
        &dir,
        &coding_principal,
        BoardTool::CreateTask.as_str(),
        json!({ "title": "From Coding Chat" }),
    )
    .await?;
    assert_mcp_creator_conversation(
        &coding_created,
        "Coding Session",
        coding_conv_id,
        "coding",
        Some("Fix checkout race"),
        true,
    );

    assert!(store.delete_conversation(&project_id, pm_conv_id)?);
    let detail_after_delete: serde_json::Value = call_board_tool_ok(
        &store,
        &dir,
        &pm_principal,
        BoardTool::GetTask.as_str(),
        json!({ "task_id": pm_task_id }),
    )
    .await?;
    assert_mcp_creator_conversation(
        &detail_after_delete,
        "Project Manager",
        pm_conv_id,
        "manager",
        None,
        false,
    );
    Ok(())
}

fn owner_creator_principals(
    store: &SqliteStore,
    project_id: &ProjectId,
    pm_conv_id: beamshift_core::ledger::ConversationId,
    coding_conv_id: beamshift_core::ledger::ConversationId,
) -> Result<(McpPrincipal, McpPrincipal, McpPrincipal), Box<dyn Error>> {
    let owner_role_id = seeded_owner_role_id(store)?;
    let mut pm = McpPrincipal::for_role(
        String::from("jti-pm"),
        McpSubject::ManagerConversation(pm_conv_id),
        project_id.clone(),
        McpRole::ProjectManager,
        String::from("Project Manager"),
    );
    pm.role_id = Some(owner_role_id);

    let mut coding = McpPrincipal::for_role(
        String::from("jti-coding"),
        McpSubject::CodingConversation(coding_conv_id),
        project_id.clone(),
        McpRole::ProjectManager,
        String::from("Coding Session"),
    );
    coding.role_id = Some(owner_role_id);
    coding.permissions.extend([McpPermission::BoardTasksCreate]);

    let mut claim = McpPrincipal::for_role(
        String::from("jti-claim"),
        McpSubject::CodingConversation(coding_conv_id),
        project_id.clone(),
        McpRole::ManualSession,
        String::from("Coding Session"),
    );
    claim.role_id = Some(owner_role_id);
    Ok((pm, coding, claim))
}

fn create_board_only_principal(
    store: &SqliteStore,
    project_id: &ProjectId,
    coding_conv_id: beamshift_core::ledger::ConversationId,
) -> Result<McpPrincipal, Box<dyn Error>> {
    use beamshift_core::access::{
        AccessStore, AppendPermissionEventSpec, LedgerEventType, Permission, PermissionScope,
    };
    let board_only_role = store.create_role("mcp-board-only")?;
    drop(store.append_permission_event(&AppendPermissionEventSpec {
        role_id: board_only_role.id,
        scope: PermissionScope::Project(project_id.clone()),
        permission: Permission::ProjectBoardRead,
        event_type: LedgerEventType::Granted,
        actor_link_id: None,
    })?);
    let mut principal = McpPrincipal::for_role(
        String::from("jti-board-only"),
        McpSubject::CodingConversation(coding_conv_id),
        project_id.clone(),
        McpRole::ManualSession,
        String::from("Board Only"),
    );
    principal.role_id = Some(board_only_role.id);
    Ok(principal)
}

#[tokio::test]
async fn mcp_creator_visibility_gates_by_role_and_resolves_claims() -> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-mcp-task-creator-rbac")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let (project_id, pm_conv_id, coding_conv_id) =
        setup_mcp_creator_project_and_conversations(&store, &dir)?;
    let (pm_principal, coding_principal, claim_principal) =
        owner_creator_principals(&store, &project_id, pm_conv_id, coding_conv_id)?;

    let pm_created: serde_json::Value = call_board_tool_ok(
        &store,
        &dir,
        &pm_principal,
        BoardTool::CreateTask.as_str(),
        json!({ "title": "From PM" }),
    )
    .await?;
    let pm_task_id = pm_created["id"].as_i64().ok_or("missing pm task id")?;
    let coding_created: serde_json::Value = call_board_tool_ok(
        &store,
        &dir,
        &coding_principal,
        BoardTool::CreateTask.as_str(),
        json!({ "title": "From Coding Chat" }),
    )
    .await?;
    let coding_task_id = coding_created["id"]
        .as_i64()
        .ok_or("missing coding task id")?;
    drop(store.update_task(
        TaskId::new(pm_task_id),
        &TaskPatch {
            status: Some(TaskStatus::Ready),
            ..TaskPatch::default()
        },
        None,
    )?);

    let claimed: serde_json::Value = call_board_tool_ok(
        &store,
        &dir,
        &claim_principal,
        BoardTool::ClaimTask.as_str(),
        json!({ "task_id": pm_task_id, "isolation_mode": "in_tree" }),
    )
    .await?;
    assert_mcp_creator_conversation(
        &claimed["task"],
        "Project Manager",
        pm_conv_id,
        "manager",
        Some("Architecture discussion"),
        true,
    );
    let released: serde_json::Value = call_board_tool_ok(
        &store,
        &dir,
        &claim_principal,
        BoardTool::ReleaseClaim.as_str(),
        json!({ "task_id": pm_task_id, "return_to_ready": true }),
    )
    .await?;
    assert_mcp_creator_conversation(
        &released["task"],
        "Project Manager",
        pm_conv_id,
        "manager",
        Some("Architecture discussion"),
        true,
    );

    let board_only_principal = create_board_only_principal(&store, &project_id, coding_conv_id)?;
    for task_id in [pm_task_id, coding_task_id] {
        let detail: serde_json::Value = call_board_tool_ok(
            &store,
            &dir,
            &board_only_principal,
            BoardTool::GetTask.as_str(),
            json!({ "task_id": task_id }),
        )
        .await?;
        assert!(detail["created_by"].get("conversation").is_none());
    }
    let overview: serde_json::Value = call_board_tool_ok(
        &store,
        &dir,
        &board_only_principal,
        BoardTool::GetOverview.as_str(),
        json!({}),
    )
    .await?;
    for task in overview["tasks"]
        .as_array()
        .ok_or("missing overview tasks")?
    {
        assert!(task["created_by"].get("conversation").is_none());
    }
    Ok(())
}
