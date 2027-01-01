// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use beamshift_core::HarnessId;
use beamshift_core::ledger::{LedgerStore, ReasoningEffort};
use beamshift_core::mcp_auth::{McpPermission, McpPrincipal, McpRole, McpSubject};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::subagent::{NewSubagentRun, SubagentAttenuation, SubagentStore};
use beamshift_store::SqliteStore;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use uuid::Uuid;

use crate::bus::ChangeHub;
use crate::mcp_tools::types::ToolContent;
use crate::mcp_tools::{BoardTool, McpToolContext, ToolInvocation, call_tool, test_claim_runtime};
use crate::subagent_manager::test_support::TestSubagentRuntime;

pub(super) struct TempDirGuard(pub(super) PathBuf);

impl TempDirGuard {
    pub(super) fn new(prefix: &str) -> Result<Self, std::io::Error> {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.0) {
            tracing::warn!(
                path = %self.0.display(),
                %err,
                "failed to clean up git MCP test dir"
            );
        }
    }
}

pub(super) fn run_isolated_git(dir: &Path, args: &[&str]) -> Result<(), Box<dyn Error>> {
    drop(run_isolated_git_stdout(dir, args)?);
    Ok(())
}

pub(super) fn run_isolated_git_stdout(dir: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
    let output = Command::new("git")
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Test User")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test User")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

pub(super) struct GitMcpFixture {
    pub(super) dir: TempDirGuard,
    pub(super) workspace: PathBuf,
    store: Arc<SqliteStore>,
    project_id: ProjectId,
    bus: Arc<ChangeHub>,
    runtime: TestSubagentRuntime,
    schedule_notify: tokio::sync::Notify,
}

impl GitMcpFixture {
    pub(super) async fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        let dir = TempDirGuard::new(prefix)?;
        let workspace = dir.0.join("workspace");
        let data_dir = dir.0.join("data");
        fs::create_dir_all(&workspace)?;
        fs::create_dir_all(&data_dir)?;
        let store = Arc::new(SqliteStore::open(&data_dir.join("state.db"))?);
        let project_id = ProjectId::new("proj-git-mcp");
        let created = store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("Git MCP Test"),
            root_path: workspace.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(created.id, project_id);
        let (bus, tabs_signal) = ChangeHub::new();
        drop(tabs_signal);
        let bus = Arc::new(bus);
        let runtime =
            TestSubagentRuntime::new_with_store(&data_dir, Arc::clone(&store), Arc::clone(&bus))
                .await?;
        Ok(Self {
            dir,
            workspace,
            store,
            project_id,
            bus,
            runtime,
            schedule_notify: tokio::sync::Notify::new(),
        })
    }

    pub(super) fn make_subagent_principal(
        &self,
        workspace_subdir: &str,
        permissions: Option<BTreeSet<McpPermission>>,
    ) -> Result<McpPrincipal, Box<dyn Error>> {
        let conv = self.store.create_conversation(&self.project_id)?;
        let run = self.store.create_subagent(&NewSubagentRun {
            parent_conversation_id: conv.id,
            parent_subagent_id: None,
            project_id: self.project_id.clone(),
            role: String::from("code-review-correctness"),
            task_prompt: String::from("Review"),
            workspace_subdir: workspace_subdir.to_owned(),
            harness: HarnessId::parse("pi")?,
            model: String::from("demo/m1"),
            reasoning_effort: ReasoningEffort::High,
            depth: 1,
            review_link: None,
            invocation: None,
        })?;
        let parent = McpPrincipal::for_role(
            String::from("jti-parent"),
            McpSubject::CodingConversation(conv.id),
            self.project_id.clone(),
            McpRole::ManualSession,
            String::from("Session"),
        );
        let perms = permissions.unwrap_or_else(|| {
            parent
                .permissions
                .iter()
                .copied()
                .filter(|perm| perm.is_read_only_for_subagent())
                .collect()
        });
        Ok(parent.attenuate_for_subagent(
            format!("jti-sub-{}", run.id.as_i64()),
            run.id,
            "Reviewer",
            &SubagentAttenuation {
                allowed_permissions: Some(perms),
                allow_nested_subagents: false,
                ..SubagentAttenuation::default()
            },
        )?)
    }

    async fn invoke(
        &self,
        principal: &McpPrincipal,
        tool: BoardTool,
        args: Value,
    ) -> Result<(bool, String), Box<dyn Error>> {
        let ctx = McpToolContext {
            store: &self.store,
            data_dir: &self.dir.0,
            bus: &self.bus,
            schedule_notify: &self.schedule_notify,
            subagents: &self.runtime.subagents,
            claim_runtime: test_claim_runtime(&self.store),
            draft_renderer: crate::mcp_tools::test_draft_renderer(&self.dir.0),
        };
        let ToolInvocation::Result(res) =
            call_tool(&ctx, principal, tool.as_str(), Some(args)).await
        else {
            return Err(format!("unknown tool {}", tool.as_str()).into());
        };
        let Some(ToolContent::Text { text }) = res.content.first() else {
            return Err("expected text payload".into());
        };
        Ok((res.is_error == Some(true), text.clone()))
    }

    pub(super) async fn call_ok<T: DeserializeOwned>(
        &self,
        principal: &McpPrincipal,
        tool: BoardTool,
        args: Value,
    ) -> Result<T, Box<dyn Error>> {
        let (is_err, text) = self.invoke(principal, tool, args).await?;
        if is_err {
            return Err(format!("{} returned error: {text}", tool.as_str()).into());
        }
        Ok(serde_json::from_str(&text)?)
    }

    pub(super) async fn call_err(
        &self,
        principal: &McpPrincipal,
        tool: BoardTool,
        args: Value,
    ) -> Result<String, Box<dyn Error>> {
        let (is_err, text) = self.invoke(principal, tool, args).await?;
        if !is_err {
            return Err(format!("expected {} to fail, got: {text}", tool.as_str()).into());
        }
        Ok(text)
    }

    pub(super) async fn finish(self) {
        self.runtime.shutdown().await;
    }
}

#[derive(Deserialize)]
pub(super) struct GitStatusRes {
    #[serde(default)]
    pub(super) workspace_subdir: String,
    pub(super) git_root: String,
    pub(super) scope_path: String,
    pub(super) output: String,
    pub(super) offset_bytes: usize,
    pub(super) truncated: bool,
    pub(super) next_offset_bytes: Option<usize>,
}

#[derive(Deserialize)]
pub(super) struct GitDiffRes {
    pub(super) git_root: String,
    pub(super) scope_path: String,
    pub(super) base_ref: Option<String>,
    pub(super) staged: bool,
    pub(super) stat_only: bool,
    pub(super) output: String,
    pub(super) offset_bytes: usize,
    pub(super) truncated: bool,
    pub(super) next_offset_bytes: Option<usize>,
}

#[derive(Deserialize)]
pub(super) struct GitLogRes {
    pub(super) git_root: String,
    pub(super) scope_path: String,
    pub(super) rev: String,
    pub(super) limit: Option<u32>,
    pub(super) output: String,
    pub(super) offset_bytes: usize,
    pub(super) truncated: bool,
    pub(super) next_offset_bytes: Option<usize>,
}

#[derive(Deserialize)]
pub(super) struct GitShowRes {
    pub(super) git_root: String,
    pub(super) scope_path: String,
    pub(super) rev: String,
    pub(super) stat_only: bool,
    pub(super) file_content: bool,
    pub(super) output: String,
    pub(super) offset_bytes: usize,
    pub(super) truncated: bool,
    pub(super) next_offset_bytes: Option<usize>,
}
