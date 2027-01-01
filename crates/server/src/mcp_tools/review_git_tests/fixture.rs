// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use beamshift_core::board::{BoardStore, NewTask, TaskId, TaskStatus, TaskTrack};
use beamshift_core::ledger::ConversationId;
use beamshift_core::mcp_auth::{McpPrincipal, McpRole, McpSubject};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::task_claim::SubjectLiveness;
use beamshift_store::SqliteStore;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::bus::ChangeHub;
use crate::subagent_manager::test_support::TestSubagentRuntime;
use crate::task_claims::{ClaimLivenessProbe, ClaimRuntime, LivenessBatchFuture};

use super::super::types::{CallToolResult, ToolContent};
use super::super::{BoardTool, McpToolContext, ToolInvocation, call_tool};

struct ConstantLivenessProbe(SubjectLiveness);

impl ClaimLivenessProbe for ConstantLivenessProbe {
    fn probe_subjects<'a>(&'a self, subjects: &'a [McpSubject]) -> LivenessBatchFuture<'a> {
        let state = self.0;
        Box::pin(async move { subjects.iter().map(|s| (s.clone(), state)).collect() })
    }
}

pub(super) struct TempDir(pub(super) PathBuf);

impl TempDir {
    pub(super) fn new(prefix: &str) -> Result<Self, std::io::Error> {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.0) {
            tracing::warn!(path = %self.0.display(), %err, "cleanup failed");
        }
    }
}

pub(super) fn run_git(dir: &Path, args: &[&str]) -> Result<(), Box<dyn Error>> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output()?;
    if !out.status.success() {
        return Err(format!(
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    Ok(())
}

pub(super) fn init_clean_repo(dir: &Path) -> Result<(), Box<dyn Error>> {
    fs::create_dir_all(dir)?;
    run_git(dir, &["init", "-b", "main"])?;
    run_git(dir, &["config", "user.name", "Test"])?;
    run_git(dir, &["config", "user.email", "test@example.com"])?;
    fs::write(dir.join("README.md"), "repo\n")?;
    run_git(dir, &["add", "README.md"])?;
    run_git(dir, &["commit", "-m", "initial"])?;
    Ok(())
}

pub(super) fn manual_principal(project_id: &ProjectId, conv_id: i64) -> McpPrincipal {
    McpPrincipal::for_role(
        format!("jti-review-{conv_id}"),
        McpSubject::CodingConversation(ConversationId::new(conv_id)),
        project_id.clone(),
        McpRole::ManualSession,
        format!("Session #{conv_id}"),
    )
}

pub(super) fn manager_principal(project_id: &ProjectId, conv_id: i64) -> McpPrincipal {
    McpPrincipal::for_role(
        format!("jti-review-pm-{conv_id}"),
        McpSubject::ManagerConversation(ConversationId::new(conv_id)),
        project_id.clone(),
        McpRole::ProjectManager,
        format!("Manager #{conv_id}"),
    )
}

pub(super) fn text_of(result: &CallToolResult) -> Result<&str, Box<dyn Error>> {
    match result.content.first() {
        Some(ToolContent::Text { text }) => Ok(text.as_str()),
        _ => Err("missing text content".into()),
    }
}

pub(super) fn assert_ok(result: &CallToolResult) -> Result<&str, Box<dyn Error>> {
    let text = text_of(result)?;
    assert!(result.is_error.is_none(), "unexpected tool error: {text}");
    Ok(text)
}

pub(super) fn assert_err(result: &CallToolResult) -> Result<&str, Box<dyn Error>> {
    assert_eq!(result.is_error, Some(true));
    text_of(result)
}

pub(super) struct RepoFixture {
    pub(super) dir: TempDir,
    pub(super) store: Arc<SqliteStore>,
    pub(super) project_id: ProjectId,
    pub(super) primary: PathBuf,
    pub(super) wt: PathBuf,
}

impl RepoFixture {
    pub(super) fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        let dir = TempDir::new(prefix)?;
        let store = Arc::new(SqliteStore::open(&dir.0)?);
        let primary = dir.0.join("primary");
        let wt = dir.0.join("wt-task");
        init_clean_repo(&primary)?;
        run_git(
            &primary,
            &[
                "worktree",
                "add",
                "-b",
                "wt-task",
                &wt.to_string_lossy(),
                "HEAD",
            ],
        )?;
        let project_id = ProjectId::new(Uuid::new_v4().to_string());
        let created = store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("Review Git Repo"),
            root_path: primary.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(created.id, project_id);
        Ok(Self {
            dir,
            store,
            project_id,
            primary,
            wt,
        })
    }

    pub(super) fn create_task(
        &self,
        parent: Option<TaskId>,
        status: TaskStatus,
        title: &str,
    ) -> Result<TaskId, Box<dyn Error>> {
        let task = self.store.create_task(
            &NewTask {
                project_id: self.project_id.clone(),
                parent_task_id: parent,
                milestone_id: None,
                title: title.to_owned(),
                description: String::new(),
                status: Some(status),
                track: Some(TaskTrack::Manual),
                task_type: None,
            },
            None,
        )?;
        Ok(task.id)
    }

    pub(super) async fn call(
        &self,
        actor: &McpPrincipal,
        tool: BoardTool,
        args: Value,
    ) -> Result<CallToolResult, Box<dyn Error>> {
        invoke_tool(&self.store, &self.dir.0, actor, tool, args).await
    }

    pub(super) async fn claim(
        &self,
        actor: &McpPrincipal,
        id: TaskId,
        mode: &str,
        path: Option<&Path>,
    ) -> Result<(), Box<dyn Error>> {
        let args = match path {
            Some(p) => json!({
                "task_id": id.as_i64(),
                "isolation_mode": mode,
                "path": p.to_string_lossy(),
            }),
            None => json!({ "task_id": id.as_i64(), "isolation_mode": mode }),
        };
        assert!(!assert_ok(&self.call(actor, BoardTool::ClaimTask, args).await?)?.is_empty());
        Ok(())
    }

    pub(super) async fn set_status(
        &self,
        actor: &McpPrincipal,
        tool: BoardTool,
        id: TaskId,
        status: &str,
    ) -> Result<CallToolResult, Box<dyn Error>> {
        self.call(
            actor,
            tool,
            json!({ "task_id": id.as_i64(), "status": status }),
        )
        .await
    }
}

pub(super) async fn invoke_tool(
    store: &Arc<SqliteStore>,
    data_dir: &Path,
    actor: &McpPrincipal,
    tool: BoardTool,
    args: Value,
) -> Result<CallToolResult, Box<dyn Error>> {
    let (bus, tabs_signal) = ChangeHub::new();
    drop(tabs_signal);
    let bus = Arc::new(bus);
    let runtime =
        TestSubagentRuntime::new_with_store(data_dir, Arc::clone(store), Arc::clone(&bus)).await?;
    let schedule_notify = tokio::sync::Notify::new();
    let probe: Arc<dyn ClaimLivenessProbe> =
        Arc::new(ConstantLivenessProbe(SubjectLiveness::Alive));
    let ctx = McpToolContext {
        store,
        data_dir,
        bus: &bus,
        schedule_notify: &schedule_notify,
        subagents: &runtime.subagents,
        claim_runtime: ClaimRuntime::with_probe(Arc::clone(store), probe, None, None),
        draft_renderer: super::super::test_draft_renderer(data_dir),
    };
    let invocation = call_tool(&ctx, actor, tool.as_str(), Some(args)).await;
    runtime.shutdown().await;
    match invocation {
        ToolInvocation::Result(result) => Ok(result),
        ToolInvocation::UnknownTool(name) => Err(format!("unknown tool: {name}").into()),
    }
}
