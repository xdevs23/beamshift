// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::error::Error;
use std::fs;
use std::path::PathBuf;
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
                "failed to clean up fs MCP test dir"
            );
        }
    }
}

pub(super) struct FsMcpFixture {
    pub(super) dir: TempDirGuard,
    pub(super) workspace: PathBuf,
    store: Arc<SqliteStore>,
    project_id: ProjectId,
    bus: Arc<ChangeHub>,
    runtime: TestSubagentRuntime,
    schedule_notify: tokio::sync::Notify,
}

impl FsMcpFixture {
    pub(super) async fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        let dir = TempDirGuard::new(prefix)?;
        let workspace = dir.0.join("workspace");
        let data_dir = dir.0.join("data");
        fs::create_dir_all(&workspace)?;
        fs::create_dir_all(&data_dir)?;
        let store = Arc::new(SqliteStore::open(&data_dir.join("state.db"))?);
        let project_id = ProjectId::new("proj-fs-mcp");
        let created = store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("FS MCP Test"),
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
            harness: HarnessId::parse("agy")?,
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

#[derive(Debug, Deserialize)]
pub(super) struct FsDirEntryRes {
    pub(super) path: String,
    pub(super) kind: String,
    pub(super) size_bytes: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct FsWalkOutcomeRes {
    #[serde(default)]
    pub(super) timed_out: bool,
    #[serde(default)]
    pub(super) hit_visit_cap: bool,
    #[serde(default)]
    pub(super) skipped_unreadable: usize,
    #[serde(default)]
    pub(super) skipped_non_utf8: usize,
    #[serde(default)]
    pub(super) gitignore_warnings: usize,
}

#[derive(Debug, Deserialize)]
pub(super) struct FsListDirRes {
    #[serde(default)]
    pub(super) workspace_subdir: String,
    pub(super) scope_path: String,
    pub(super) entries: Vec<FsDirEntryRes>,
    pub(super) offset: usize,
    pub(super) truncated: bool,
    pub(super) next_offset: Option<usize>,
    #[serde(flatten)]
    pub(super) outcome: FsWalkOutcomeRes,
}

#[derive(Debug, Deserialize)]
pub(super) struct FsGlobRes {
    #[serde(default)]
    pub(super) workspace_subdir: String,
    pub(super) scope_path: String,
    pub(super) pattern: String,
    pub(super) matches: Vec<String>,
    pub(super) offset: usize,
    pub(super) truncated: bool,
    pub(super) next_offset: Option<usize>,
    #[serde(flatten)]
    pub(super) outcome: FsWalkOutcomeRes,
}

#[derive(Debug, Deserialize)]
pub(super) struct FsGrepMatchRes {
    pub(super) path: String,
    pub(super) line_number: usize,
    pub(super) line: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct FsGrepRes {
    #[serde(default)]
    pub(super) workspace_subdir: String,
    pub(super) scope_path: String,
    pub(super) pattern: String,
    pub(super) regex: bool,
    pub(super) matches: Vec<FsGrepMatchRes>,
    pub(super) offset: usize,
    pub(super) files_searched: usize,
    #[serde(default)]
    pub(super) skipped_binary_files: usize,
    #[serde(default)]
    pub(super) skipped_large_files: usize,
    pub(super) truncated: bool,
    pub(super) next_offset: Option<usize>,
    #[serde(flatten)]
    pub(super) outcome: FsWalkOutcomeRes,
}
