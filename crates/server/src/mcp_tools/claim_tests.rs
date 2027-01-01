// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use beamshift_core::board::{
    BoardStore, NewTask, NewTaskRelation, TaskId, TaskPatch, TaskRelationKind, TaskStatus,
    TaskTrack,
};
use beamshift_core::ledger::{ConversationId, ConversationKind, LedgerStore};
use beamshift_core::mcp_auth::{McpPrincipal, McpRole, McpSubject};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::task_claim::SubjectLiveness;
use beamshift_core::task_snippet::NewTaskSnippet;
use beamshift_store::SqliteStore;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::bus::ChangeHub;
use crate::manager_vm::workspace_dir_for;
use crate::subagent_manager::test_support::TestSubagentRuntime;
use crate::task_claims::{ClaimLivenessProbe, ClaimRuntime, LivenessBatchFuture};

use super::types::{CallToolResult, ToolContent};
use super::{BoardTool, McpToolContext, ToolInvocation, call_tool, list_tools};

struct FixedLivenessProbe {
    default: SubjectLiveness,
    overrides: HashMap<McpSubject, SubjectLiveness>,
}

impl FixedLivenessProbe {
    fn constant(state: SubjectLiveness) -> Arc<dyn ClaimLivenessProbe> {
        Arc::new(Self {
            default: state,
            overrides: HashMap::new(),
        })
    }

    fn with_overrides(
        default: SubjectLiveness,
        overrides: HashMap<McpSubject, SubjectLiveness>,
    ) -> Arc<dyn ClaimLivenessProbe> {
        Arc::new(Self { default, overrides })
    }
}

impl ClaimLivenessProbe for FixedLivenessProbe {
    fn probe_subjects<'a>(&'a self, subjects: &'a [McpSubject]) -> LivenessBatchFuture<'a> {
        Box::pin(async move {
            subjects
                .iter()
                .map(|subject| {
                    let state = self.overrides.get(subject).copied().unwrap_or(self.default);
                    (subject.clone(), state)
                })
                .collect()
        })
    }
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Result<Self, std::io::Error> {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.path) {
            tracing::warn!(path = %self.path.display(), %err, "cleanup failed");
        }
    }
}

fn run_git(dir: &Path, args: &[&str]) -> Result<(), Box<dyn Error>> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output()?;
    if !out.status.success() {
        return Err(format!(
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    Ok(())
}

fn init_clean_repo(dir: &Path) -> Result<(), Box<dyn Error>> {
    fs::create_dir_all(dir)?;
    run_git(dir, &["init", "-b", "main"])?;
    run_git(dir, &["config", "user.name", "Test"])?;
    run_git(dir, &["config", "user.email", "test@example.com"])?;
    fs::write(dir.join("README.md"), "repo\n")?;
    run_git(dir, &["add", "README.md"])?;
    run_git(dir, &["commit", "-m", "initial"])?;
    Ok(())
}

fn manual_principal(project_id: &ProjectId, conv_id: i64) -> McpPrincipal {
    McpPrincipal::for_role(
        format!("jti-manual-{conv_id}"),
        McpSubject::CodingConversation(ConversationId::new(conv_id)),
        project_id.clone(),
        McpRole::ManualSession,
        format!("Session #{conv_id}"),
    )
}

fn manager_principal(project_id: &ProjectId, conv_id: i64) -> McpPrincipal {
    McpPrincipal::for_role(
        format!("jti-pm-{conv_id}"),
        McpSubject::ManagerConversation(ConversationId::new(conv_id)),
        project_id.clone(),
        McpRole::ProjectManager,
        format!("PM #{conv_id}"),
    )
}

fn orchestrated_principal(project_id: &ProjectId) -> McpPrincipal {
    McpPrincipal::for_role(
        String::from("jti-orch"),
        McpSubject::Vm(String::from("vm-orch")),
        project_id.clone(),
        McpRole::OrchestratedAgent,
        String::from("Orchestrated Agent"),
    )
}

async fn invoke_with_probe(
    store: &Arc<SqliteStore>,
    data_dir: &Path,
    actor: &McpPrincipal,
    tool: BoardTool,
    args: Value,
    probe: Arc<dyn ClaimLivenessProbe>,
) -> Result<CallToolResult, Box<dyn Error>> {
    let (bus, tabs_signal) = ChangeHub::new();
    drop(tabs_signal);
    let bus = Arc::new(bus);
    let runtime =
        TestSubagentRuntime::new_with_store(data_dir, Arc::clone(store), Arc::clone(&bus)).await?;
    let schedule_notify = tokio::sync::Notify::new();
    let ctx = McpToolContext {
        store,
        data_dir,
        bus: &bus,
        schedule_notify: &schedule_notify,
        subagents: &runtime.subagents,
        claim_runtime: ClaimRuntime::with_probe(Arc::clone(store), probe, None, None),
        draft_renderer: super::test_draft_renderer(data_dir),
    };
    let invocation = call_tool(&ctx, actor, tool.as_str(), Some(args)).await;
    runtime.shutdown().await;
    match invocation {
        ToolInvocation::Result(result) => Ok(result),
        ToolInvocation::UnknownTool(name) => Err(format!("unknown tool: {name}").into()),
    }
}

async fn invoke_with_liveness(
    store: &Arc<SqliteStore>,
    data_dir: &Path,
    actor: &McpPrincipal,
    tool: BoardTool,
    args: Value,
    state: SubjectLiveness,
) -> Result<CallToolResult, Box<dyn Error>> {
    invoke_with_probe(
        store,
        data_dir,
        actor,
        tool,
        args,
        FixedLivenessProbe::constant(state),
    )
    .await
}

fn extract_text(result: &CallToolResult) -> Result<&str, Box<dyn Error>> {
    match result.content.first() {
        Some(ToolContent::Text { text }) => Ok(text.as_str()),
        _ => Err("missing text content".into()),
    }
}

#[tokio::test]
async fn claim_tools_are_manual_only_and_hidden_from_orchestrated_agents()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("beamshift-claim-tools-vis")?;
    let project_id = ProjectId::new(Uuid::new_v4().to_string());
    let manual = manual_principal(&project_id, 10);
    let orch = orchestrated_principal(&project_id);

    let manual_names: Vec<&str> = list_tools(&manual).into_iter().map(|t| t.name).collect();
    assert!(manual_names.contains(&"board_claim_task"));
    assert!(manual_names.contains(&"board_release_claim"));
    assert!(manual_names.contains(&"board_force_unclaim_task"));

    let orch_names: Vec<&str> = list_tools(&orch).into_iter().map(|t| t.name).collect();
    assert!(!orch_names.contains(&"board_claim_task"));
    assert!(!orch_names.contains(&"board_release_claim"));
    assert!(!orch_names.contains(&"board_force_unclaim_task"));

    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let denied = invoke_with_liveness(
        &store,
        &dir.path,
        &orch,
        BoardTool::ClaimTask,
        json!({ "task_id": 1, "isolation_mode": "read_only" }),
        SubjectLiveness::Dead,
    )
    .await?;
    assert_eq!(denied.is_error, Some(true));
    assert!(extract_text(&denied)?.contains("Permission denied"));
    Ok(())
}

async fn assert_revoked_writes_blocked(
    store: &Arc<SqliteStore>,
    data_dir: &Path,
    session_a: &McpPrincipal,
    task_id: i64,
    expected_new_owner: &str,
) -> Result<(), Box<dyn Error>> {
    for (tool, args) in [
        (
            BoardTool::MoveTaskStatus,
            json!({ "task_id": task_id, "status": "in_review" }),
        ),
        (
            BoardTool::AddEvidence,
            json!({ "task_id": task_id, "kind": "note", "title": "Stale evidence" }),
        ),
        (
            BoardTool::AddComment,
            json!({ "task_id": task_id, "body": "Stale comment" }),
        ),
        (
            BoardTool::CreateRequest,
            json!({ "task_id": task_id, "question": "Stale question?" }),
        ),
    ] {
        let blocked = invoke_with_liveness(
            store,
            data_dir,
            session_a,
            tool,
            args,
            SubjectLiveness::Alive,
        )
        .await?;
        assert_eq!(blocked.is_error, Some(true));
        let msg = extract_text(&blocked)?;
        assert!(msg.contains("STOP:"), "expected stop message, got: {msg}");
        assert!(msg.contains(expected_new_owner));
    }
    Ok(())
}

async fn assert_takeover_blocked_while_alive_or_unknown(
    store: &Arc<SqliteStore>,
    data_dir: &Path,
    session_b: &McpPrincipal,
    task_id: i64,
    wt_path: &Path,
) -> Result<(), Box<dyn Error>> {
    for (state, expected_code) in [
        (SubjectLiveness::Alive, "owner_still_running"),
        (SubjectLiveness::Unknown, "owner_liveness_unknown"),
    ] {
        let refused = invoke_with_liveness(
            store,
            data_dir,
            session_b,
            BoardTool::ClaimTask,
            json!({
                "task_id": task_id,
                "isolation_mode": "worktree",
                "path": wt_path.to_string_lossy(),
                "force_takeover": true,
            }),
            state,
        )
        .await?;
        assert_eq!(refused.is_error, Some(true));
        let refused_json: Value = serde_json::from_str(extract_text(&refused)?)?;
        assert_eq!(refused_json["code"], expected_code);

        let refused_force = invoke_with_liveness(
            store,
            data_dir,
            session_b,
            BoardTool::ForceUnclaimTask,
            json!({ "task_id": task_id }),
            state,
        )
        .await?;
        assert_eq!(refused_force.is_error, Some(true));
        let refused_force_json: Value = serde_json::from_str(extract_text(&refused_force)?)?;
        assert_eq!(refused_force_json["code"], expected_code);
        assert_eq!(
            refused_force_json["conflicting_claim"]["owner_liveness"],
            state.as_str()
        );
    }
    Ok(())
}

struct WorktreeFixture {
    store: Arc<SqliteStore>,
    project_id: ProjectId,
    wt1: PathBuf,
    task_id: i64,
}

fn setup_worktree_project(dir: &Path) -> Result<WorktreeFixture, Box<dyn Error>> {
    let store = Arc::new(SqliteStore::open(dir)?);
    let primary = dir.join("primary");
    init_clean_repo(&primary)?;
    let wt1 = dir.join("wt-1");
    run_git(
        &primary,
        &["worktree", "add", "-b", "branch-1", &wt1.to_string_lossy()],
    )?;
    let project_id = ProjectId::new(Uuid::new_v4().to_string());
    let created = store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("Takeover Repo"),
        root_path: primary.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(created.id, project_id);
    let task = store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Implement claim"),
            description: String::new(),
            status: Some(TaskStatus::Ready),
            track: Some(TaskTrack::Manual),
            task_type: None,
        },
        None,
    )?;
    Ok(WorktreeFixture {
        store,
        project_id,
        wt1,
        task_id: task.id.as_i64(),
    })
}

async fn assert_revocations_reported_and_acknowledged_once(
    store: &Arc<SqliteStore>,
    data_dir: &Path,
    session_a: &McpPrincipal,
    task_id: i64,
    expected_new_owner: &str,
) -> Result<(), Box<dyn Error>> {
    let task_detail_for_a = invoke_with_liveness(
        store,
        data_dir,
        session_a,
        BoardTool::GetTask,
        json!({ "task_id": task_id }),
        SubjectLiveness::Alive,
    )
    .await?;
    let detail_json: Value = serde_json::from_str(extract_text(&task_detail_for_a)?)?;
    assert_eq!(detail_json["revocations"][0]["reason"], "taken_over");
    assert_eq!(
        detail_json["revocations"][0]["new_owner_label"],
        expected_new_owner
    );

    let changes_for_a = invoke_with_liveness(
        store,
        data_dir,
        session_a,
        BoardTool::GetChanges,
        json!({}),
        SubjectLiveness::Alive,
    )
    .await?;
    let changes_json: Value = serde_json::from_str(extract_text(&changes_for_a)?)?;
    assert_eq!(changes_json["revocations"][0]["task_id"], task_id);

    let second_changes = invoke_with_liveness(
        store,
        data_dir,
        session_a,
        BoardTool::GetChanges,
        json!({}),
        SubjectLiveness::Alive,
    )
    .await?;
    let second_json: Value = serde_json::from_str(extract_text(&second_changes)?)?;
    assert!(second_json.get("revocations").is_none());
    Ok(())
}

fn create_ready_task(
    store: &SqliteStore,
    project_id: &ProjectId,
    parent_task_id: Option<TaskId>,
    title: &str,
) -> Result<beamshift_core::board::Task, Box<dyn Error>> {
    Ok(store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            parent_task_id,
            milestone_id: None,
            title: title.to_owned(),
            description: String::new(),
            status: parent_task_id.is_none().then_some(TaskStatus::Ready),
            track: parent_task_id.is_none().then_some(TaskTrack::Manual),
            task_type: None,
        },
        None,
    )?)
}

async fn assert_self_claim_and_drive_by_refused(
    store: &Arc<SqliteStore>,
    data_dir: &Path,
    session_a: &McpPrincipal,
    session_b: &McpPrincipal,
    task_id: i64,
    wt1: &Path,
) -> Result<(), Box<dyn Error>> {
    let self_reclaim = invoke_with_liveness(
        store,
        data_dir,
        session_a,
        BoardTool::ClaimTask,
        json!({ "task_id": task_id, "isolation_mode": "worktree", "path": wt1.to_string_lossy() }),
        SubjectLiveness::Alive,
    )
    .await?;
    assert_eq!(self_reclaim.is_error, Some(true));
    let self_json: Value = serde_json::from_str(extract_text(&self_reclaim)?)?;
    assert_eq!(self_json["code"], "already_claimed_by_self");
    assert!(
        !self_json["hint"]
            .as_str()
            .unwrap_or("")
            .contains("Coordinate with that session")
    );

    let drive_by_move = invoke_with_liveness(
        store,
        data_dir,
        session_b,
        BoardTool::MoveTaskStatus,
        json!({ "task_id": task_id, "status": "in_review" }),
        SubjectLiveness::Alive,
    )
    .await?;
    assert_eq!(drive_by_move.is_error, Some(true));
    assert!(extract_text(&drive_by_move)?.contains("actively claimed by Session #38"));
    Ok(())
}

#[tokio::test]
async fn dead_session_takeover_self_claim_and_revocation_guard_enforce_stop_semantics()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("beamshift-claim-takeover")?;
    let WorktreeFixture {
        store,
        project_id,
        wt1,
        task_id,
    } = setup_worktree_project(&dir.path)?;
    let canonical_wt1 = fs::canonicalize(&wt1)?.to_string_lossy().into_owned();
    let session_a = manual_principal(&project_id, 38);
    let session_b = manual_principal(&project_id, 42);

    let claimed = invoke_with_liveness(
        &store,
        &dir.path,
        &session_a,
        BoardTool::ClaimTask,
        json!({ "task_id": task_id, "isolation_mode": "worktree", "path": wt1.to_string_lossy() }),
        SubjectLiveness::Alive,
    )
    .await?;
    assert!(claimed.is_error.is_none());
    let claimed_json: Value = serde_json::from_str(extract_text(&claimed)?)?;
    assert_eq!(claimed_json["claim"]["owner_label"], "Session #38");
    assert_eq!(claimed_json["claim"]["canonical_path"], canonical_wt1);
    assert_eq!(claimed_json["task"]["status"], "in_progress");

    assert_self_claim_and_drive_by_refused(
        &store, &dir.path, &session_a, &session_b, task_id, &wt1,
    )
    .await?;

    fs::write(wt1.join("wip.txt"), "unfinished work\n")?;
    assert_takeover_blocked_while_alive_or_unknown(&store, &dir.path, &session_b, task_id, &wt1)
        .await?;

    let conflict_dead = invoke_with_liveness(
        &store,
        &dir.path,
        &session_b,
        BoardTool::ClaimTask,
        json!({ "task_id": task_id, "isolation_mode": "worktree", "path": wt1.to_string_lossy() }),
        SubjectLiveness::Dead,
    )
    .await?;
    assert_eq!(conflict_dead.is_error, Some(true));
    let conflict_dead_json: Value = serde_json::from_str(extract_text(&conflict_dead)?)?;
    assert_eq!(conflict_dead_json["code"], "task_already_claimed");
    assert_eq!(
        conflict_dead_json["conflicting_claim"]["owner_alive"],
        false
    );

    let takeover_ok = invoke_with_liveness(
        &store,
        &dir.path,
        &session_b,
        BoardTool::ClaimTask,
        json!({
            "task_id": task_id,
            "isolation_mode": "worktree",
            "path": wt1.to_string_lossy(),
            "force_takeover": true,
        }),
        SubjectLiveness::Dead,
    )
    .await?;
    assert!(takeover_ok.is_error.is_none());
    let takeover_json: Value = serde_json::from_str(extract_text(&takeover_ok)?)?;
    assert_eq!(takeover_json["claim"]["owner_label"], "Session #42");
    assert_eq!(takeover_json["replaced_owner_label"], "Session #38");

    assert_revocations_reported_and_acknowledged_once(
        &store,
        &dir.path,
        &session_a,
        task_id,
        "Session #42",
    )
    .await?;
    assert_revoked_writes_blocked(&store, &dir.path, &session_a, task_id, "Session #42").await?;

    run_git(&wt1, &["add", "wip.txt"])?;
    run_git(&wt1, &["commit", "-m", "Finish unfinished work"])?;

    let moved_by_b = invoke_with_liveness(
        &store,
        &dir.path,
        &session_b,
        BoardTool::MoveTaskStatus,
        json!({ "task_id": task_id, "status": "in_review" }),
        SubjectLiveness::Alive,
    )
    .await?;
    assert!(moved_by_b.is_error.is_none());
    assert!(store.get_task_claim(TaskId::new(task_id))?.is_none());

    let follow_up_evidence_by_b = invoke_with_liveness(
        &store,
        &dir.path,
        &session_b,
        BoardTool::AddEvidence,
        json!({ "task_id": task_id, "kind": "note", "title": "Verified" }),
        SubjectLiveness::Alive,
    )
    .await?;
    assert!(follow_up_evidence_by_b.is_error.is_none());
    Ok(())
}

#[tokio::test]
async fn force_unclaim_releases_dead_session_and_returns_task_to_ready()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("beamshift-claim-force-unclaim")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let primary = dir.path.join("primary");
    init_clean_repo(&primary)?;

    let project_id = ProjectId::new(Uuid::new_v4().to_string());
    let created = store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("Force Unclaim Repo"),
        root_path: primary.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(created.id, project_id);
    let task = create_ready_task(&store, &project_id, None, "Research task")?;

    let session_a = manual_principal(&project_id, 50);
    let session_b = manual_principal(&project_id, 51);

    let claimed = invoke_with_liveness(
        &store,
        &dir.path,
        &session_a,
        BoardTool::ClaimTask,
        json!({ "task_id": task.id.as_i64(), "isolation_mode": "read_only" }),
        SubjectLiveness::Alive,
    )
    .await?;
    assert!(claimed.is_error.is_none());

    let forced = invoke_with_liveness(
        &store,
        &dir.path,
        &session_b,
        BoardTool::ForceUnclaimTask,
        json!({ "task_id": task.id.as_i64(), "return_to_ready": true }),
        SubjectLiveness::Dead,
    )
    .await?;
    assert!(forced.is_error.is_none());
    let forced_json: Value = serde_json::from_str(extract_text(&forced)?)?;
    assert_eq!(forced_json["released"], true);
    assert_eq!(forced_json["returned_to_ready"], true);
    assert_eq!(forced_json["previous_owner_label"], "Session #50");
    assert_eq!(forced_json["task"]["status"], "ready");

    let blocked_a = invoke_with_liveness(
        &store,
        &dir.path,
        &session_a,
        BoardTool::MoveTaskStatus,
        json!({ "task_id": task.id.as_i64(), "status": "in_review" }),
        SubjectLiveness::Alive,
    )
    .await?;
    assert_eq!(blocked_a.is_error, Some(true));
    assert!(extract_text(&blocked_a)?.contains("force-released"));

    let shelved = store.update_task(
        task.id,
        &TaskPatch {
            status: Some(TaskStatus::Recorded),
            ..TaskPatch::default()
        },
        None,
    )?;
    assert_eq!(shelved.status, TaskStatus::Recorded);
    Ok(())
}

fn setup_local_repo_project(
    dir: &Path,
    name: &str,
) -> Result<(Arc<SqliteStore>, ProjectId), Box<dyn Error>> {
    let store = Arc::new(SqliteStore::open(dir)?);
    let primary = dir.join("primary");
    init_clean_repo(&primary)?;
    let project_id = ProjectId::new(Uuid::new_v4().to_string());
    drop(store.create_project(&NewProject {
        id: project_id.clone(),
        name: name.to_owned(),
        root_path: primary.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?);
    Ok((store, project_id))
}

async fn claim_then_take_over_read_only(
    store: &Arc<SqliteStore>,
    data_dir: &Path,
    first: &McpPrincipal,
    second: &McpPrincipal,
    task_id: TaskId,
) -> Result<(), Box<dyn Error>> {
    assert!(
        invoke_with_liveness(
            store,
            data_dir,
            first,
            BoardTool::ClaimTask,
            json!({ "task_id": task_id.as_i64(), "isolation_mode": "read_only" }),
            SubjectLiveness::Alive,
        )
        .await?
        .is_error
        .is_none()
    );
    assert!(
        invoke_with_liveness(
            store,
            data_dir,
            second,
            BoardTool::ClaimTask,
            json!({
                "task_id": task_id.as_i64(),
                "isolation_mode": "read_only",
                "force_takeover": true,
            }),
            SubjectLiveness::Dead,
        )
        .await?
        .is_error
        .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn revoked_session_blocked_across_relations_drafts_snippets_and_subtasks()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("beamshift-claim-all-mutations")?;
    let (store, project_id) = setup_local_repo_project(&dir.path, "All Mutations Repo")?;
    let pm_conv =
        store.create_conversation_for_kind(&project_id, ConversationKind::Manager, None)?;
    let parent = create_ready_task(&store, &project_id, None, "Parent task")?;
    let subtask = create_ready_task(&store, &project_id, Some(parent.id), "Child task")?;
    let other_task = create_ready_task(&store, &project_id, None, "Other task")?;
    let relation = store.create_task_relation(
        &NewTaskRelation {
            project_id: project_id.clone(),
            from_task_id: parent.id,
            to_task_id: other_task.id,
            kind: TaskRelationKind::RelatedTo,
        },
        None,
    )?;
    let snippet = store.create_task_snippet(
        parent.id,
        &NewTaskSnippet::new(String::from("quote"), "source")?,
        None,
    )?;

    let pm_a = manager_principal(&project_id, pm_conv.id.as_i64());
    let session_b = manual_principal(&project_id, 88);
    let ws_dir = workspace_dir_for(&dir.path, pm_conv.id);
    fs::create_dir_all(&ws_dir)?;
    fs::write(ws_dir.join("plan.md"), "# Plan\n")?;
    claim_then_take_over_read_only(&store, &dir.path, &pm_a, &session_b, parent.id).await?;

    let (p, s, o) = (
        parent.id.as_i64(),
        subtask.id.as_i64(),
        other_task.id.as_i64(),
    );
    for (tool, args) in [
        (
            BoardTool::CreateTaskRelation,
            json!({ "from_task_id": p, "to_task_id": o, "kind": "depends_on" }),
        ),
        (
            BoardTool::DeleteTaskRelation,
            json!({ "relation_id": relation.id.as_i64() }),
        ),
        (
            BoardTool::AttachDraft,
            json!({ "task_id": p, "kind": "design", "title": "Plan", "file_path": "plan.html" }),
        ),
        (
            BoardTool::AddSnippet,
            json!({ "task_id": p, "content": "new quote" }),
        ),
        (
            BoardTool::DeleteSnippet,
            json!({ "snippet_id": snippet.id.as_i64() }),
        ),
        (
            BoardTool::CreateTask,
            json!({ "title": "Subtask after revoke", "parent_task_id": p }),
        ),
        (
            BoardTool::UpdateTask,
            json!({ "task_id": s, "title": "Mutate child" }),
        ),
        (
            BoardTool::AddComment,
            json!({ "task_id": s, "body": "Child comment" }),
        ),
        (
            BoardTool::CreateRequest,
            json!({ "task_id": s, "question": "Child request?" }),
        ),
    ] {
        let blocked =
            invoke_with_liveness(&store, &dir.path, &pm_a, tool, args, SubjectLiveness::Alive)
                .await?;
        assert_eq!(blocked.is_error, Some(true), "expected {tool:?} blocked");
        assert!(extract_text(&blocked)?.contains("STOP:"));
    }
    Ok(())
}

#[tokio::test]
async fn scoped_task_id_and_live_subtask_shelve_and_track_change_protection()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("beamshift-claim-scope-and-live")?;
    let (store, project_id) = setup_local_repo_project(&dir.path, "Scope Repo")?;
    let task1 = create_ready_task(&store, &project_id, None, "Scoped parent")?;
    let sub1 = create_ready_task(&store, &project_id, Some(task1.id), "Scoped child")?;
    let task2 = create_ready_task(&store, &project_id, None, "Outside scope")?;

    let mut scoped = manual_principal(&project_id, 61);
    scoped.scoped_task_id = Some(task1.id);
    let out_of_scope = invoke_with_liveness(
        &store,
        &dir.path,
        &scoped,
        BoardTool::ClaimTask,
        json!({ "task_id": task2.id.as_i64(), "isolation_mode": "read_only" }),
        SubjectLiveness::Alive,
    )
    .await?;
    assert_eq!(out_of_scope.is_error, Some(true));
    assert!(extract_text(&out_of_scope)?.contains("Task not found"));

    assert!(
        invoke_with_liveness(
            &store,
            &dir.path,
            &scoped,
            BoardTool::ClaimTask,
            json!({ "task_id": sub1.id.as_i64(), "isolation_mode": "read_only" }),
            SubjectLiveness::Alive,
        )
        .await?
        .is_error
        .is_none()
    );

    let pm_conv =
        store.create_conversation_for_kind(&project_id, ConversationKind::Manager, None)?;
    let pm = manager_principal(&project_id, pm_conv.id.as_i64());
    for (tool, args) in [
        (
            BoardTool::MoveTaskStatus,
            json!({ "task_id": task1.id.as_i64(), "status": "recorded" }),
        ),
        (
            BoardTool::UpdateTask,
            json!({ "task_id": task1.id.as_i64(), "track": "orchestrated" }),
        ),
    ] {
        let blocked =
            invoke_with_liveness(&store, &dir.path, &pm, tool, args, SubjectLiveness::Alive)
                .await?;
        assert_eq!(blocked.is_error, Some(true));
        assert!(extract_text(&blocked)?.contains("actively claimed"));
    }

    let human_completed = store.update_task(
        sub1.id,
        &TaskPatch {
            status: Some(TaskStatus::InReview),
            ..TaskPatch::default()
        },
        None,
    )?;
    assert_eq!(human_completed.status, TaskStatus::InReview);
    assert!(
        invoke_with_liveness(
            &store,
            &dir.path,
            &scoped,
            BoardTool::AddComment,
            json!({ "task_id": sub1.id.as_i64(), "body": "Follow-up note" }),
            SubjectLiveness::Alive,
        )
        .await?
        .is_error
        .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn batched_overview_liveness_reports_per_subject_state() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("beamshift-claim-overview-batch")?;
    let (store, project_id) = setup_local_repo_project(&dir.path, "Overview Repo")?;
    let task = create_ready_task(&store, &project_id, None, "Batched task")?;
    let pm_conv =
        store.create_conversation_for_kind(&project_id, ConversationKind::Manager, None)?;
    let pm = manager_principal(&project_id, pm_conv.id.as_i64());

    let mut overrides = HashMap::new();
    overrides.extend([(pm.sub.clone(), SubjectLiveness::Dead)]);
    let mixed_probe = FixedLivenessProbe::with_overrides(SubjectLiveness::Alive, overrides);
    assert!(
        invoke_with_probe(
            &store,
            &dir.path,
            &pm,
            BoardTool::ClaimTask,
            json!({ "task_id": task.id.as_i64(), "isolation_mode": "read_only" }),
            Arc::clone(&mixed_probe),
        )
        .await?
        .is_error
        .is_none()
    );
    let overview = invoke_with_probe(
        &store,
        &dir.path,
        &pm,
        BoardTool::GetOverview,
        json!({}),
        mixed_probe,
    )
    .await?;
    let overview_json: Value = serde_json::from_str(extract_text(&overview)?)?;
    let entry = overview_json["tasks"]
        .as_array()
        .and_then(|list| list.iter().find(|item| item["id"] == task.id.as_i64()))
        .ok_or("missing task in overview")?;
    assert_eq!(entry["claim"]["owner_alive"], false);
    assert_eq!(entry["claim"]["owner_liveness"], "dead");
    Ok(())
}

struct NestedWorktreeFixture {
    store: Arc<SqliteStore>,
    project_id: ProjectId,
    wt_a: PathBuf,
    wt_a_sub: PathBuf,
    wt_b: PathBuf,
    plain_sub: PathBuf,
    unrelated: PathBuf,
}

fn setup_nested_worktree_project(dir: &Path) -> Result<NestedWorktreeFixture, Box<dyn Error>> {
    let store = Arc::new(SqliteStore::open(dir)?);
    let primary = dir.join("primary");
    init_clean_repo(&primary)?;
    fs::write(primary.join(".gitignore"), ".cache/\n")?;
    run_git(&primary, &["add", ".gitignore"])?;
    run_git(&primary, &["commit", "-m", "ignore cache"])?;

    let wt_root = primary.join(".cache").join("worktrees");
    fs::create_dir_all(&wt_root)?;
    let wt_a = wt_root.join("wt-a");
    let wt_b = wt_root.join("wt-b");
    run_git(
        &primary,
        &["worktree", "add", "-b", "wt-a", &wt_a.to_string_lossy()],
    )?;
    run_git(
        &primary,
        &["worktree", "add", "-b", "wt-b", &wt_b.to_string_lossy()],
    )?;
    let wt_a_sub = wt_a.join("subdir");
    fs::create_dir_all(&wt_a_sub)?;
    let plain_sub = primary.join("subdir");
    fs::create_dir_all(&plain_sub)?;
    let unrelated = primary.join(".cache").join("other");
    init_clean_repo(&unrelated)?;

    let project_id = ProjectId::new(Uuid::new_v4().to_string());
    drop(store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("Nested Worktrees"),
        root_path: primary.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?);

    Ok(NestedWorktreeFixture {
        store,
        project_id,
        wt_a,
        wt_a_sub,
        wt_b,
        plain_sub,
        unrelated,
    })
}

async fn claim_worktree_via_mcp(
    fx: &NestedWorktreeFixture,
    data_dir: &Path,
    actor: &McpPrincipal,
    task_id: TaskId,
    path: &Path,
) -> Result<CallToolResult, Box<dyn Error>> {
    invoke_with_liveness(
        &fx.store,
        data_dir,
        actor,
        BoardTool::ClaimTask,
        json!({
            "task_id": task_id.as_i64(),
            "isolation_mode": "worktree",
            "path": path.to_string_lossy(),
        }),
        SubjectLiveness::Alive,
    )
    .await
}

#[tokio::test]
async fn nested_linked_worktrees_coexist_with_in_tree_and_reject_overlaps_and_subdirs()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("beamshift-claim-nested-mcp")?;
    let fx = setup_nested_worktree_project(&dir.path)?;

    let task_in_tree = create_ready_task(&fx.store, &fx.project_id, None, "Primary in-tree")?;
    let task_wt_a = create_ready_task(&fx.store, &fx.project_id, None, "Nested wt-a")?;
    let task_wt_b = create_ready_task(&fx.store, &fx.project_id, None, "Nested wt-b")?;
    let task_extra = create_ready_task(&fx.store, &fx.project_id, None, "Extra task")?;

    let session_in_tree = manual_principal(&fx.project_id, 71);
    let session_wt_a = manual_principal(&fx.project_id, 72);
    let session_wt_b = manual_principal(&fx.project_id, 73);
    let session_extra = manual_principal(&fx.project_id, 74);

    assert!(
        invoke_with_liveness(
            &fx.store,
            &dir.path,
            &session_in_tree,
            BoardTool::ClaimTask,
            json!({ "task_id": task_in_tree.id.as_i64(), "isolation_mode": "in_tree" }),
            SubjectLiveness::Alive,
        )
        .await?
        .is_error
        .is_none()
    );

    let claimed_wt_a =
        claim_worktree_via_mcp(&fx, &dir.path, &session_wt_a, task_wt_a.id, &fx.wt_a).await?;
    assert!(claimed_wt_a.is_error.is_none());
    let claimed_wt_a_json: Value = serde_json::from_str(extract_text(&claimed_wt_a)?)?;
    assert_eq!(
        claimed_wt_a_json["claim"]["canonical_path"],
        fs::canonicalize(&fx.wt_a)?.to_string_lossy().as_ref()
    );

    assert!(
        claim_worktree_via_mcp(&fx, &dir.path, &session_wt_b, task_wt_b.id, &fx.wt_b)
            .await?
            .is_error
            .is_none()
    );

    for conflicting_path in [&fx.wt_a, &fx.wt_a_sub] {
        let conflict = claim_worktree_via_mcp(
            &fx,
            &dir.path,
            &session_extra,
            task_extra.id,
            conflicting_path,
        )
        .await?;
        assert_eq!(conflict.is_error, Some(true));
        let conflict_json: Value = serde_json::from_str(extract_text(&conflict)?)?;
        assert_eq!(conflict_json["code"], "path_already_claimed");
    }

    for (rejected_path, expected_msg) in [
        (&fx.plain_sub, "resolves inside the primary Git checkout"),
        (&fx.unrelated, "not an accessible checkout"),
    ] {
        let rejected =
            claim_worktree_via_mcp(&fx, &dir.path, &session_extra, task_extra.id, rejected_path)
                .await?;
        assert_eq!(rejected.is_error, Some(true));
        assert!(extract_text(&rejected)?.contains(expected_msg));
    }

    assert!(
        invoke_with_liveness(
            &fx.store,
            &dir.path,
            &session_in_tree,
            BoardTool::ReleaseClaim,
            json!({ "task_id": task_in_tree.id.as_i64(), "return_to_ready": true }),
            SubjectLiveness::Alive,
        )
        .await?
        .is_error
        .is_none()
    );
    assert!(
        invoke_with_liveness(
            &fx.store,
            &dir.path,
            &session_in_tree,
            BoardTool::ClaimTask,
            json!({ "task_id": task_in_tree.id.as_i64(), "isolation_mode": "in_tree" }),
            SubjectLiveness::Alive,
        )
        .await?
        .is_error
        .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn claim_task_defaults_to_isolated_worktree_on_git_repos() -> Result<(), Box<dyn Error>> {
    use beamshift_core::worktree::{NewProjectWorktree, WorktreeId, WorktreeStore};

    let dir = TempDir::new("beamshift-claim-default-worktree")?;
    let WorktreeFixture {
        store,
        project_id,
        wt1,
        task_id,
    } = setup_worktree_project(&dir.path)?;
    let canonical_wt1 = fs::canonicalize(&wt1)?.to_string_lossy().into_owned();

    let wt_id = WorktreeId::new("wt-session-1");
    drop(store.create_worktree(&NewProjectWorktree {
        id: wt_id.clone(),
        project_id: project_id.clone(),
        name: String::from("branch-1"),
        branch: Some(String::from("branch-1")),
        path: wt1.to_string_lossy().into_owned(),
        is_primary: false,
    })?);
    let wt_conv =
        store.create_conversation_for_kind(&project_id, ConversationKind::Coding, Some(&wt_id))?;
    let wt_session = manual_principal(&project_id, wt_conv.id.as_i64());

    let implicit_claim = invoke_with_liveness(
        &store,
        &dir.path,
        &wt_session,
        BoardTool::ClaimTask,
        json!({ "task_id": task_id }),
        SubjectLiveness::Alive,
    )
    .await?;
    assert!(
        implicit_claim.is_error.is_none(),
        "unexpected error: {}",
        extract_text(&implicit_claim)?
    );
    let implicit_json: Value = serde_json::from_str(extract_text(&implicit_claim)?)?;
    assert_eq!(implicit_json["claim"]["isolation_mode"], "worktree");
    assert_eq!(implicit_json["claim"]["canonical_path"], canonical_wt1);

    let released = invoke_with_liveness(
        &store,
        &dir.path,
        &wt_session,
        BoardTool::ReleaseClaim,
        json!({ "task_id": task_id, "return_to_ready": true }),
        SubjectLiveness::Alive,
    )
    .await?;
    assert!(released.is_error.is_none());

    let explicit_wt_no_path = invoke_with_liveness(
        &store,
        &dir.path,
        &wt_session,
        BoardTool::ClaimTask,
        json!({ "task_id": task_id, "isolation_mode": "worktree" }),
        SubjectLiveness::Alive,
    )
    .await?;
    assert!(explicit_wt_no_path.is_error.is_none());
    let explicit_wt_json: Value = serde_json::from_str(extract_text(&explicit_wt_no_path)?)?;
    assert_eq!(explicit_wt_json["claim"]["isolation_mode"], "worktree");
    assert_eq!(explicit_wt_json["claim"]["canonical_path"], canonical_wt1);

    let second_task = create_ready_task(&store, &project_id, None, "Primary checkout task")?;
    let in_tree_conv = store.create_in_tree_coding_conversation(&project_id)?;
    let in_tree_session = manual_principal(&project_id, in_tree_conv.id.as_i64());

    let missing_wt_on_primary = invoke_with_liveness(
        &store,
        &dir.path,
        &in_tree_session,
        BoardTool::ClaimTask,
        json!({ "task_id": second_task.id.as_i64() }),
        SubjectLiveness::Alive,
    )
    .await?;
    assert_eq!(missing_wt_on_primary.is_error, Some(true));
    assert!(
        extract_text(&missing_wt_on_primary)?
            .contains("requires an isolated working directory path")
    );

    let explicit_in_tree = invoke_with_liveness(
        &store,
        &dir.path,
        &in_tree_session,
        BoardTool::ClaimTask,
        json!({ "task_id": second_task.id.as_i64(), "isolation_mode": "in_tree" }),
        SubjectLiveness::Alive,
    )
    .await?;
    assert!(explicit_in_tree.is_error.is_none());
    let in_tree_json: Value = serde_json::from_str(extract_text(&explicit_in_tree)?)?;
    assert_eq!(in_tree_json["claim"]["isolation_mode"], "in_tree");
    Ok(())
}

#[tokio::test]
async fn claim_task_defaults_to_in_tree_on_non_git_local_project() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("beamshift-claim-default-non-git")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let non_git_dir = dir.path.join("plain-local");
    fs::create_dir_all(&non_git_dir)?;
    let non_git_pid = ProjectId::new(Uuid::new_v4().to_string());
    drop(store.create_project(&NewProject {
        id: non_git_pid.clone(),
        name: String::from("Plain Local"),
        root_path: non_git_dir.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?);
    let non_git_task = create_ready_task(&store, &non_git_pid, None, "Plain local task")?;
    let non_git_session = manual_principal(&non_git_pid, 99);
    let non_git_claim = invoke_with_liveness(
        &store,
        &dir.path,
        &non_git_session,
        BoardTool::ClaimTask,
        json!({ "task_id": non_git_task.id.as_i64() }),
        SubjectLiveness::Alive,
    )
    .await?;
    assert!(non_git_claim.is_error.is_none());
    let non_git_json: Value = serde_json::from_str(extract_text(&non_git_claim)?)?;
    assert_eq!(non_git_json["claim"]["isolation_mode"], "in_tree");
    assert_eq!(
        non_git_json["claim"]["canonical_path"],
        fs::canonicalize(&non_git_dir)?.to_string_lossy().as_ref()
    );
    Ok(())
}

#[tokio::test]
async fn claim_task_defaults_to_in_tree_from_repo_manifest_primary_without_path()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("beamshift-claim-default-repo")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let repo_ws = dir.path.join("repo-primary");
    fs::create_dir_all(repo_ws.join(".repo/manifests"))?;
    fs::write(
        repo_ws.join(".repo/manifests/default.xml"),
        r#"<manifest><project name="p/one" path="apps/one" /></manifest>"#,
    )?;
    std::os::unix::fs::symlink("manifests/default.xml", repo_ws.join(".repo/manifest.xml"))?;
    init_clean_repo(&repo_ws.join("apps/one"))?;

    let pid = ProjectId::new(Uuid::new_v4().to_string());
    drop(store.create_project(&NewProject {
        id: pid.clone(),
        name: String::from("Repo Project"),
        root_path: repo_ws.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?);
    let task = create_ready_task(&store, &pid, None, "Repo primary task")?;
    let session = manual_principal(&pid, 101);
    let claimed = invoke_with_liveness(
        &store,
        &dir.path,
        &session,
        BoardTool::ClaimTask,
        json!({ "task_id": task.id.as_i64() }),
        SubjectLiveness::Alive,
    )
    .await?;
    assert!(
        claimed.is_error.is_none(),
        "expected default claim on .repo primary checkout to succeed, got: {}",
        extract_text(&claimed)?
    );
    let claimed_json: Value = serde_json::from_str(extract_text(&claimed)?)?;
    assert_eq!(claimed_json["claim"]["isolation_mode"], "in_tree");
    assert_eq!(
        claimed_json["claim"]["canonical_path"],
        fs::canonicalize(&repo_ws)?.to_string_lossy().as_ref()
    );
    Ok(())
}
