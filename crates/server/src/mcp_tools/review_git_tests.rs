// SPDX-License-Identifier: AGPL-3.0-only

mod fixture;

use std::error::Error;
use std::fs;
use std::sync::Arc;

use beamshift_core::HarnessId;
use beamshift_core::board::{BoardStore, NewTask, TaskStatus, TaskTrack};
use beamshift_core::ledger::{LedgerStore, ReasoningEffort};
use beamshift_core::mcp_auth::{McpPermission, McpPrincipal, McpRole, McpSubject};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::subagent::{NewSubagentRun, SubagentId, SubagentStore};
use beamshift_core::task_checkout::{NewTaskCheckout, TaskCheckoutStore};
use beamshift_core::worktree::{NewProjectWorktree, WorktreeId, WorktreeStore};
use beamshift_store::SqliteStore;
use serde_json::{Value, json};
use uuid::Uuid;

use super::BoardTool;
use super::review_git::parse_porcelain_v1_z;
use fixture::{
    RepoFixture, TempDir, assert_err, assert_ok, invoke_tool, manager_principal, manual_principal,
    run_git,
};

#[test]
fn parse_porcelain_v1_z_counts_renames_once_and_samples_first_five() {
    let empty = parse_porcelain_v1_z(b"");
    assert_eq!(empty.dirty_count, 0);
    assert!(empty.sample_paths.is_empty());

    let raw = b" M a.rs\0A  b.rs\0R  new name.rs\0old name.rs\0?? c.txt\0MM d.rs\0 D e.rs\0?? f.rs\0!! target/\0";
    let parsed = parse_porcelain_v1_z(raw);
    assert_eq!(parsed.dirty_count, 7);
    assert_eq!(
        parsed.sample_paths,
        vec![
            String::from("a.rs"),
            String::from("b.rs"),
            String::from("old name.rs -> new name.rs"),
            String::from("c.txt"),
            String::from("d.rs"),
        ]
    );
}

#[tokio::test]
async fn clean_committed_worktree_allows_in_review_via_move_and_update()
-> Result<(), Box<dyn Error>> {
    let fx = RepoFixture::new("beamshift-review-git-clean")?;
    let actor = manual_principal(&fx.project_id, 10);

    let task_move = fx.create_task(None, TaskStatus::Ready, "Move task")?;
    fx.claim(&actor, task_move, "worktree", Some(&fx.wt))
        .await?;
    fs::write(fx.wt.join("committed.rs"), "pub fn ok() {}\n")?;
    run_git(&fx.wt, &["add", "committed.rs"])?;
    run_git(&fx.wt, &["commit", "-m", "Add committed.rs"])?;

    let moved = fx
        .set_status(&actor, BoardTool::MoveTaskStatus, task_move, "in_review")
        .await?;
    let moved_json: Value = serde_json::from_str(assert_ok(&moved)?)?;
    assert_eq!(moved_json["status"], "in_review");

    let pm = manager_principal(&fx.project_id, 100);
    let task_update = fx.create_task(None, TaskStatus::Ready, "Update task")?;
    fx.claim(&pm, task_update, "worktree", Some(&fx.wt)).await?;
    let updated = fx
        .set_status(&pm, BoardTool::UpdateTask, task_update, "in_review")
        .await?;
    let updated_json: Value = serde_json::from_str(assert_ok(&updated)?)?;
    assert_eq!(updated_json["status"], "in_review");
    Ok(())
}

#[tokio::test]
async fn dirty_modified_and_staged_changes_reject_in_review_on_move_and_update()
-> Result<(), Box<dyn Error>> {
    let fx = RepoFixture::new("beamshift-review-git-dirty-tracked")?;
    let actor = manager_principal(&fx.project_id, 11);
    let task_id = fx.create_task(None, TaskStatus::Ready, "Original title")?;
    fx.claim(&actor, task_id, "worktree", Some(&fx.wt)).await?;

    fs::write(fx.wt.join("README.md"), "unstaged edit\n")?;
    let rejected_move = fx
        .set_status(&actor, BoardTool::MoveTaskStatus, task_id, "in_review")
        .await?;
    let move_msg = assert_err(&rejected_move)?;
    assert!(move_msg.contains("1 uncommitted change") && move_msg.contains("README.md"));
    assert!(move_msg.contains("Commit or clean up"));

    run_git(&fx.wt, &["add", "README.md"])?;
    let rejected_update = fx
        .call(
            &actor,
            BoardTool::UpdateTask,
            json!({
                "task_id": task_id.as_i64(),
                "title": "Mutated title",
                "status": "in_review",
            }),
        )
        .await?;
    let update_msg = assert_err(&rejected_update)?;
    assert!(update_msg.contains("1 uncommitted change") && update_msg.contains("README.md"));

    let stored = fx.store.get_task(task_id)?.ok_or("task missing")?;
    assert_eq!(stored.status, TaskStatus::InProgress);
    assert_eq!(stored.title, "Original title");
    assert!(fx.store.get_task_claim(task_id)?.is_some());
    Ok(())
}

#[tokio::test]
async fn untracked_non_ignored_files_reject_in_review_but_allow_other_statuses()
-> Result<(), Box<dyn Error>> {
    let fx = RepoFixture::new("beamshift-review-git-untracked")?;
    let actor = manual_principal(&fx.project_id, 12);
    let parent_id = fx.create_task(None, TaskStatus::Ready, "Parent")?;
    let sub_id = fx.create_task(Some(parent_id), TaskStatus::Ready, "Subtask")?;
    fx.claim(&actor, parent_id, "worktree", Some(&fx.wt))
        .await?;

    for idx in 1..=7 {
        fs::write(fx.wt.join(format!("untracked-{idx}.txt")), "wip\n")?;
    }

    let sub_in_progress = fx
        .set_status(&actor, BoardTool::MoveTaskStatus, sub_id, "in_progress")
        .await?;
    assert!(!assert_ok(&sub_in_progress)?.is_empty());

    let sub_ready = fx
        .set_status(&actor, BoardTool::MoveTaskStatus, sub_id, "ready")
        .await?;
    assert!(!assert_ok(&sub_ready)?.is_empty());

    let done_res = fx
        .set_status(&actor, BoardTool::MoveTaskStatus, sub_id, "done")
        .await?;
    assert!(!assert_ok(&done_res)?.is_empty());

    let rejected = fx
        .set_status(&actor, BoardTool::MoveTaskStatus, parent_id, "in_review")
        .await?;
    let msg = assert_err(&rejected)?;
    assert!(msg.contains("7 uncommitted changes") && msg.contains("and 2 more"));
    assert!(msg.contains("untracked-1.txt"));
    Ok(())
}

#[tokio::test]
async fn ignored_files_in_cache_target_and_gitignore_allow_in_review() -> Result<(), Box<dyn Error>>
{
    let fx = RepoFixture::new("beamshift-review-git-ignored")?;
    fs::write(fx.wt.join(".gitignore"), ".cache/\ntarget/\n*.log\n")?;
    run_git(&fx.wt, &["add", ".gitignore"])?;
    run_git(&fx.wt, &["commit", "-m", "Add gitignore"])?;

    let actor = manual_principal(&fx.project_id, 13);
    let task_id = fx.create_task(None, TaskStatus::Ready, "Ignored test")?;
    fx.claim(&actor, task_id, "worktree", Some(&fx.wt)).await?;

    fs::create_dir_all(fx.wt.join(".cache/scratch"))?;
    fs::write(fx.wt.join(".cache/scratch/temp.txt"), "ephemeral\n")?;
    fs::create_dir_all(fx.wt.join("target/debug"))?;
    fs::write(fx.wt.join("target/debug/bin"), "artifact\n")?;
    fs::write(fx.wt.join("run.log"), "logs\n")?;

    let res = fx
        .set_status(&actor, BoardTool::MoveTaskStatus, task_id, "in_review")
        .await?;
    assert!(!assert_ok(&res)?.is_empty());
    Ok(())
}

#[tokio::test]
async fn non_git_project_directory_allows_in_review_unaffected() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("beamshift-review-non-git")?;
    let project_dir = dir.0.join("plain-folder");
    fs::create_dir_all(&project_dir)?;
    fs::write(project_dir.join("notes.txt"), "not a git repo\n")?;

    let store = Arc::new(SqliteStore::open(&dir.0)?);
    let project_id = ProjectId::new(Uuid::new_v4().to_string());
    let created = store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("Plain Project"),
        root_path: project_dir.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(created.id, project_id);

    let manual = manual_principal(&project_id, 14);
    let pm = manager_principal(&project_id, 114);
    for (actor, tool, title) in [
        (&manual, BoardTool::MoveTaskStatus, "Plain move"),
        (&pm, BoardTool::UpdateTask, "Plain update"),
    ] {
        let task = store.create_task(
            &NewTask {
                project_id: project_id.clone(),
                parent_task_id: None,
                milestone_id: None,
                title: title.to_owned(),
                description: String::new(),
                status: Some(TaskStatus::InProgress),
                track: Some(TaskTrack::Manual),
                task_type: None,
            },
            None,
        )?;
        let res = invoke_tool(
            &store,
            &dir.0,
            actor,
            tool,
            json!({ "task_id": task.id.as_i64(), "status": "in_review" }),
        )
        .await?;
        assert!(!assert_ok(&res)?.is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn in_tree_unclaimed_and_read_only_claims_resolve_expected_checkout()
-> Result<(), Box<dyn Error>> {
    let fx = RepoFixture::new("beamshift-review-git-modes")?;
    let actor = manual_principal(&fx.project_id, 15);

    let in_tree_task = fx.create_task(None, TaskStatus::Ready, "In-tree")?;
    fx.claim(&actor, in_tree_task, "in_tree", Some(&fx.primary))
        .await?;
    fs::write(fx.primary.join("in-tree.txt"), "wip\n")?;
    let rej_in_tree = fx
        .set_status(&actor, BoardTool::MoveTaskStatus, in_tree_task, "in_review")
        .await?;
    assert!(assert_err(&rej_in_tree)?.contains("in-tree.txt"));
    run_git(&fx.primary, &["add", "in-tree.txt"])?;
    run_git(&fx.primary, &["commit", "-m", "Commit in-tree"])?;
    let ok_in_tree = fx
        .set_status(&actor, BoardTool::MoveTaskStatus, in_tree_task, "in_review")
        .await?;
    assert!(!assert_ok(&ok_in_tree)?.is_empty());

    let unclaimed = fx.create_task(None, TaskStatus::InProgress, "Unclaimed")?;
    fs::write(fx.primary.join("dirty-primary.txt"), "uncommitted\n")?;
    let rej_unclaimed = fx
        .set_status(&actor, BoardTool::MoveTaskStatus, unclaimed, "in_review")
        .await?;
    assert!(assert_err(&rej_unclaimed)?.contains("dirty-primary.txt"));

    let readonly_task = fx.create_task(None, TaskStatus::Ready, "Research")?;
    fx.claim(&actor, readonly_task, "read_only", None).await?;
    let ok_ro = fx
        .set_status(
            &actor,
            BoardTool::MoveTaskStatus,
            readonly_task,
            "in_review",
        )
        .await?;
    assert!(!assert_ok(&ok_ro)?.is_empty());
    Ok(())
}

#[tokio::test]
async fn subagent_worktree_subdir_checks_its_own_checkout() -> Result<(), Box<dyn Error>> {
    let fx = RepoFixture::new("beamshift-review-git-subagent")?;
    fs::write(fx.primary.join("dirty-primary.txt"), "uncommitted\n")?;

    let nested_wt = fx.primary.join(".cache/worktrees/wt-sub");
    fs::create_dir_all(fx.primary.join(".cache/worktrees"))?;
    run_git(
        &fx.primary,
        &[
            "worktree",
            "add",
            "-b",
            "wt-sub",
            &nested_wt.to_string_lossy(),
            "HEAD",
        ],
    )?;
    let conv = fx.store.create_conversation(&fx.project_id)?;
    let subagent = fx.store.create_subagent(&NewSubagentRun {
        parent_conversation_id: conv.id,
        parent_subagent_id: None,
        project_id: fx.project_id.clone(),
        role: String::from("worker"),
        task_prompt: String::from("work"),
        workspace_subdir: String::from(".cache/worktrees/wt-sub"),
        harness: HarnessId::parse("pi")?,
        model: String::from("demo/m1"),
        reasoning_effort: ReasoningEffort::Medium,
        depth: 1,
        review_link: None,
        invocation: None,
    })?;
    let sub_principal = McpPrincipal::for_role(
        String::from("jti-subagent"),
        McpSubject::Subagent(SubagentId::new(subagent.id.as_i64())),
        fx.project_id.clone(),
        McpRole::ManualSession,
        String::from("Subagent"),
    );

    let sub_clean = fx.create_task(None, TaskStatus::InProgress, "Sub clean")?;
    let ok_clean = fx
        .set_status(
            &sub_principal,
            BoardTool::MoveTaskStatus,
            sub_clean,
            "in_review",
        )
        .await?;
    assert!(!assert_ok(&ok_clean)?.is_empty());

    let sub_dirty = fx.create_task(None, TaskStatus::InProgress, "Sub dirty")?;
    fs::write(nested_wt.join("sub-wip.rs"), "fn wip() {}\n")?;
    let rej_dirty = fx
        .set_status(
            &sub_principal,
            BoardTool::MoveTaskStatus,
            sub_dirty,
            "in_review",
        )
        .await?;
    assert!(assert_err(&rej_dirty)?.contains("sub-wip.rs"));
    Ok(())
}

#[tokio::test]
async fn hardened_in_review_check_never_executes_fsmonitor_or_hooks() -> Result<(), Box<dyn Error>>
{
    let fx = RepoFixture::new("beamshift-review-git-hardened")?;
    let marker = fx.dir.0.join("fsmonitor-executed");
    let hook_cmd = format!("sh -c 'touch \"{}\"'", marker.display());
    run_git(&fx.primary, &["config", "core.fsmonitor", &hook_cmd])?;

    let actor = manual_principal(&fx.project_id, 16);
    let task_id = fx.create_task(None, TaskStatus::InProgress, "Hardened")?;
    let res = fx
        .set_status(&actor, BoardTool::MoveTaskStatus, task_id, "in_review")
        .await?;
    assert!(!assert_ok(&res)?.is_empty());
    assert!(!marker.exists());
    Ok(())
}

#[tokio::test]
async fn associated_task_checkout_worktree_enforces_cleanliness_without_active_claim()
-> Result<(), Box<dyn Error>> {
    let fx = RepoFixture::new("beamshift-review-git-task-checkout")?;
    fs::write(fx.primary.join("dirty-primary.txt"), "primary wip\n")?;

    let wt_id = WorktreeId::new(Uuid::new_v4().to_string());
    let created_wt = fx.store.create_worktree(&NewProjectWorktree {
        id: wt_id.clone(),
        project_id: fx.project_id.clone(),
        name: String::from("wt-task"),
        branch: Some(String::from("wt-task")),
        path: fx.wt.to_string_lossy().into_owned(),
        is_primary: false,
    })?;
    assert_eq!(created_wt.id, wt_id);

    let task_id = fx.create_task(None, TaskStatus::InProgress, "Checkout task")?;
    let created_checkout = fx.store.create_task_checkout(&NewTaskCheckout {
        task_id,
        project_id: fx.project_id.clone(),
        worktree_id: wt_id,
        conversation_id: None,
        branch: String::from("wt-task"),
    })?;
    assert_eq!(created_checkout.task_id, task_id);

    let actor = manual_principal(&fx.project_id, 17);
    fs::write(fx.wt.join("checkout-wip.rs"), "fn wip() {}\n")?;
    let rejected = fx
        .set_status(&actor, BoardTool::MoveTaskStatus, task_id, "in_review")
        .await?;
    assert!(assert_err(&rejected)?.contains("checkout-wip.rs"));

    run_git(&fx.wt, &["add", "checkout-wip.rs"])?;
    run_git(&fx.wt, &["commit", "-m", "Commit checkout work"])?;
    let pm = manager_principal(&fx.project_id, 117);
    let allowed = fx
        .set_status(&pm, BoardTool::UpdateTask, task_id, "in_review")
        .await?;
    assert!(!assert_ok(&allowed)?.is_empty());
    Ok(())
}

#[tokio::test]
async fn combined_reparent_and_in_review_checks_new_parents_dirty_worktree()
-> Result<(), Box<dyn Error>> {
    let fx = RepoFixture::new("beamshift-review-git-reparent")?;
    let actor = manager_principal(&fx.project_id, 18);
    let parent_id = fx.create_task(None, TaskStatus::Ready, "Parent")?;
    fx.claim(&actor, parent_id, "worktree", Some(&fx.wt))
        .await?;
    fs::write(fx.wt.join("parent-wip.rs"), "fn wip() {}\n")?;

    let child_id = fx.create_task(None, TaskStatus::InProgress, "Detached child")?;
    let rejected = fx
        .call(
            &actor,
            BoardTool::UpdateTask,
            json!({
                "task_id": child_id.as_i64(),
                "parent_task_id": parent_id.as_i64(),
                "status": "in_review",
            }),
        )
        .await?;
    let msg = assert_err(&rejected)?;
    assert!(msg.contains("parent-wip.rs"));
    Ok(())
}

#[tokio::test]
async fn forged_gitfile_and_missing_git_read_permission_fail_closed() -> Result<(), Box<dyn Error>>
{
    let fx = RepoFixture::new("beamshift-review-git-confinement")?;
    let mut no_git_read = manual_principal(&fx.project_id, 19);
    assert!(no_git_read.permissions.remove(&McpPermission::GitRead));

    let secret_task = fx.create_task(None, TaskStatus::InProgress, "Redacted paths")?;
    fs::write(fx.primary.join("secret-file.rs"), "fn hidden() {}\n")?;
    let redacted = fx
        .set_status(
            &no_git_read,
            BoardTool::MoveTaskStatus,
            secret_task,
            "in_review",
        )
        .await?;
    let redacted_msg = assert_err(&redacted)?;
    assert!(redacted_msg.contains("1 uncommitted change"));
    assert!(!redacted_msg.contains("secret-file.rs"));

    let escaped_dir = TempDir::new("beamshift-review-git-forged")?;
    let outside_repo = escaped_dir.0.join("outside-repo");
    fs::create_dir_all(&outside_repo)?;
    run_git(&outside_repo, &["init"])?;
    run_git(&outside_repo, &["config", "user.email", "t@example.com"])?;
    run_git(&outside_repo, &["config", "user.name", "Test"])?;
    fs::write(outside_repo.join("outside-secret.txt"), "secret\n")?;
    run_git(&outside_repo, &["add", "outside-secret.txt"])?;
    run_git(&outside_repo, &["commit", "-m", "Init outside"])?;

    let forged_project_dir = escaped_dir.0.join("forged-project");
    fs::create_dir_all(&forged_project_dir)?;
    fs::write(
        forged_project_dir.join(".git"),
        format!("gitdir: {}\n", outside_repo.join(".git").display()),
    )?;

    let store = Arc::new(SqliteStore::open(&escaped_dir.0.join("data"))?);
    let project_id = ProjectId::new(String::from("proj-forged"));
    let created = store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("Forged"),
        root_path: forged_project_dir.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(created.id, project_id);
    let forged_task = store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            milestone_id: None,
            parent_task_id: None,
            title: String::from("Forged task"),
            description: String::new(),
            status: Some(TaskStatus::InProgress),
            track: Some(TaskTrack::Manual),
            task_type: None,
        },
        None,
    )?;
    let actor = manual_principal(&project_id, 20);
    let forged_res = invoke_tool(
        &store,
        &forged_project_dir,
        &actor,
        BoardTool::MoveTaskStatus,
        json!({ "task_id": forged_task.id.as_i64(), "status": "in_review" }),
    )
    .await?;
    let forged_msg = assert_err(&forged_res)?;
    assert!(forged_msg.contains("safety confinement"));
    assert!(!forged_msg.contains("outside-secret.txt"));
    Ok(())
}
