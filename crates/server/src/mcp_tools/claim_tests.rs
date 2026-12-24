// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use beamshift_core::board::{BoardStore, NewTask, TaskPatch, TaskStatus, TaskTrack};
use beamshift_core::ledger::ConversationId;
use beamshift_core::mcp_auth::{McpPrincipal, McpRole, McpSubject};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_store::SqliteStore;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::bus::ChangeHub;
use crate::subagent_manager::test_support::TestSubagentRuntime;
use crate::task_claims::ClaimLivenessRuntime;

use super::types::{CallToolResult, ToolContent};
use super::{BoardTool, McpToolContext, ToolInvocation, call_tool, list_tools};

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

fn orchestrated_principal(project_id: &ProjectId) -> McpPrincipal {
    McpPrincipal::for_role(
        String::from("jti-orch"),
        McpSubject::Vm(String::from("vm-orch")),
        project_id.clone(),
        McpRole::OrchestratedAgent,
        String::from("Orchestrated Agent"),
    )
}

async fn invoke_with_liveness(
    store: &Arc<SqliteStore>,
    data_dir: &Path,
    actor: &McpPrincipal,
    tool: BoardTool,
    args: Value,
    alive: bool,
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
        claim_runtime: ClaimLivenessRuntime::Fixed { store, alive },
    };
    let invocation = call_tool(&ctx, actor, tool.as_str(), Some(args)).await;
    runtime.shutdown().await;
    match invocation {
        ToolInvocation::Result(result) => Ok(result),
        ToolInvocation::UnknownTool(name) => Err(format!("unknown tool: {name}").into()),
    }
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
        false,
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
            BoardTool::UpdateTask,
            json!({ "task_id": task_id, "title": "Stale edit" }),
        ),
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
    ] {
        let blocked = invoke_with_liveness(store, data_dir, session_a, tool, args, true).await?;
        assert_eq!(blocked.is_error, Some(true));
        let msg = extract_text(&blocked)?;
        assert!(msg.contains("STOP:"), "expected stop message, got: {msg}");
        assert!(msg.contains(expected_new_owner));
    }
    Ok(())
}

async fn assert_takeover_blocked_while_alive(
    store: &Arc<SqliteStore>,
    data_dir: &Path,
    session_b: &McpPrincipal,
    task_id: i64,
    wt_path: &Path,
) -> Result<(), Box<dyn Error>> {
    let refused_alive = invoke_with_liveness(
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
        true,
    )
    .await?;
    assert_eq!(refused_alive.is_error, Some(true));
    let refused_force_alive = invoke_with_liveness(
        store,
        data_dir,
        session_b,
        BoardTool::ForceUnclaimTask,
        json!({ "task_id": task_id }),
        true,
    )
    .await?;
    assert_eq!(refused_force_alive.is_error, Some(true));
    let refused_force_json: Value = serde_json::from_str(extract_text(&refused_force_alive)?)?;
    assert_eq!(refused_force_json["code"], "owner_still_running");
    assert_eq!(refused_force_json["conflicting_claim"]["owner_alive"], true);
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
    let _project = store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("Takeover Repo"),
        root_path: primary.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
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

async fn assert_revocations_reported(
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
        true,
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
        true,
    )
    .await?;
    let changes_json: Value = serde_json::from_str(extract_text(&changes_for_a)?)?;
    assert_eq!(changes_json["revocations"][0]["task_id"], task_id);
    Ok(())
}

#[tokio::test]
async fn dead_session_takeover_and_revocation_guard_enforce_stop_semantics()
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
        true,
    )
    .await?;
    assert!(claimed.is_error.is_none());
    let claimed_json: Value = serde_json::from_str(extract_text(&claimed)?)?;
    assert_eq!(claimed_json["claim"]["owner_label"], "Session #38");
    assert_eq!(claimed_json["claim"]["canonical_path"], canonical_wt1);
    assert_eq!(claimed_json["task"]["status"], "in_progress");

    fs::write(wt1.join("wip.txt"), "unfinished work\n")?;
    assert_takeover_blocked_while_alive(&store, &dir.path, &session_b, task_id, &wt1).await?;

    let conflict_dead = invoke_with_liveness(
        &store,
        &dir.path,
        &session_b,
        BoardTool::ClaimTask,
        json!({ "task_id": task_id, "isolation_mode": "worktree", "path": wt1.to_string_lossy() }),
        false,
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
        false,
    )
    .await?;
    assert!(takeover_ok.is_error.is_none());
    let takeover_json: Value = serde_json::from_str(extract_text(&takeover_ok)?)?;
    assert_eq!(takeover_json["claim"]["owner_label"], "Session #42");
    assert_eq!(takeover_json["replaced_owner_label"], "Session #38");

    assert_revocations_reported(&store, &dir.path, &session_a, task_id, "Session #42").await?;
    assert_revoked_writes_blocked(&store, &dir.path, &session_a, task_id, "Session #42").await?;

    let moved_by_b = invoke_with_liveness(
        &store,
        &dir.path,
        &session_b,
        BoardTool::MoveTaskStatus,
        json!({ "task_id": task_id, "status": "in_review" }),
        true,
    )
    .await?;
    assert!(moved_by_b.is_error.is_none());
    assert!(
        store
            .get_task_claim(beamshift_core::board::TaskId::new(task_id))?
            .is_none()
    );

    let follow_up_evidence_by_b = invoke_with_liveness(
        &store,
        &dir.path,
        &session_b,
        BoardTool::AddEvidence,
        json!({ "task_id": task_id, "kind": "note", "title": "Verified" }),
        true,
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
    let _project = store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("Force Unclaim Repo"),
        root_path: primary.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    let task = store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Research task"),
            description: String::new(),
            status: Some(TaskStatus::Ready),
            track: Some(TaskTrack::Manual),
            task_type: None,
        },
        None,
    )?;

    let session_a = manual_principal(&project_id, 50);
    let session_b = manual_principal(&project_id, 51);

    let claimed = invoke_with_liveness(
        &store,
        &dir.path,
        &session_a,
        BoardTool::ClaimTask,
        json!({ "task_id": task.id.as_i64(), "isolation_mode": "read_only" }),
        true,
    )
    .await?;
    assert!(claimed.is_error.is_none());

    let forced = invoke_with_liveness(
        &store,
        &dir.path,
        &session_b,
        BoardTool::ForceUnclaimTask,
        json!({ "task_id": task.id.as_i64(), "return_to_ready": true }),
        false,
    )
    .await?;
    assert!(forced.is_error.is_none());
    let forced_json: Value = serde_json::from_str(extract_text(&forced)?)?;
    assert_eq!(forced_json["released"], true);
    assert_eq!(forced_json["previous_owner_label"], "Session #50");
    assert_eq!(forced_json["task"]["status"], "ready");

    let blocked_a = invoke_with_liveness(
        &store,
        &dir.path,
        &session_a,
        BoardTool::UpdateTask,
        json!({ "task_id": task.id.as_i64(), "description": "stale" }),
        true,
    )
    .await?;
    assert_eq!(blocked_a.is_error, Some(true));
    assert!(extract_text(&blocked_a)?.contains("force-released"));

    let _shelved = store.update_task(
        task.id,
        &TaskPatch {
            status: Some(TaskStatus::Recorded),
            ..TaskPatch::default()
        },
        None,
    )?;
    Ok(())
}
