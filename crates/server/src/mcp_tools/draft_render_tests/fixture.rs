// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fs;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use beamshift_core::board::{BoardStore, NewTask, TaskId, TaskStatus, TaskTrack};
use beamshift_core::board_draft::{DraftId, DraftKind, DraftTarget, NewBoardDraft};
use beamshift_core::board_event::BoardEventActor;
use beamshift_core::ledger::ConversationId;
use beamshift_core::mcp_auth::{McpPrincipal, McpRole, McpSubject};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::terminal::TabId;
use beamshift_store::SqliteStore;
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use crate::bus::ChangeHub;
use crate::draft_renderer::{
    DraftHtmlRenderer, DraftRenderError, DraftRenderLayout, DraftRenderRequest, DraftRenderTheme,
    RenderedDraftBatch, RenderedDraftImage,
};

use super::super::types::{CallToolResult, ToolContent};
use super::super::{BoardTool, McpToolContext, ToolInvocation, call_tool};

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
        drop(fs::remove_dir_all(&self.path));
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RecordedRenderCall {
    pub(super) layouts: Vec<DraftRenderLayout>,
    pub(super) theme: DraftRenderTheme,
    pub(super) state: Option<String>,
    pub(super) html_len: usize,
}

pub(super) struct StubDraftRenderer {
    available_states: Vec<String>,
    calls: Mutex<Vec<RecordedRenderCall>>,
}

impl StubDraftRenderer {
    pub(super) fn new(states: &[&str]) -> Self {
        Self {
            available_states: states.iter().map(|s| (*s).to_owned()).collect(),
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn calls(&self) -> Vec<RecordedRenderCall> {
        self.calls
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }
}

pub(super) fn stub_png(width: u32, height: u32, tag: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(24 + tag.len());
    bytes.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
    bytes.extend_from_slice(&13_u32.to_be_bytes());
    bytes.extend_from_slice(b"IHDR");
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(tag.as_bytes());
    bytes
}

impl DraftHtmlRenderer for StubDraftRenderer {
    fn render_html<'a>(
        &'a self,
        request: DraftRenderRequest<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<RenderedDraftBatch, DraftRenderError>> + Send + 'a>>
    {
        if let Ok(mut guard) = self.calls.lock() {
            guard.push(RecordedRenderCall {
                layouts: request.layouts.clone(),
                theme: request.theme,
                state: request.state.map(ToOwned::to_owned),
                html_len: request.html_bytes.len(),
            });
        }
        let available_states = self.available_states.clone();
        let wanted_state = request.state.map(ToOwned::to_owned);
        let layouts = request.layouts;
        let theme = request.theme;
        Box::pin(async move {
            if let Some(ref state_name) = wanted_state
                && !available_states.iter().any(|item| item == state_name)
            {
                return Err(DraftRenderError::UnknownState {
                    requested: state_name.clone(),
                    available: available_states,
                });
            }
            let renders = layouts
                .into_iter()
                .map(|layout| {
                    let (w, h) = layout.viewport();
                    let tag = format!(
                        "{}:{}:{}",
                        layout.as_str(),
                        theme.as_str(),
                        wanted_state.as_deref().unwrap_or("default")
                    );
                    RenderedDraftImage {
                        layout,
                        theme,
                        state: wanted_state.clone(),
                        width: w,
                        height: h,
                        png_bytes: stub_png(w, h, &tag),
                    }
                })
                .collect();
            Ok(RenderedDraftBatch {
                renders,
                available_states,
            })
        })
    }
}

#[derive(Deserialize)]
pub(super) struct RenderEntryPayload {
    pub(super) layout: String,
    pub(super) theme: String,
    pub(super) state: Option<String>,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) size_bytes: u64,
}

#[derive(Deserialize)]
pub(super) struct RenderedDraftPayload {
    pub(super) id: i64,
    pub(super) media_type: String,
    pub(super) size_bytes: u64,
    pub(super) rendered: bool,
    pub(super) renders: Vec<RenderEntryPayload>,
    pub(super) available_layouts: Vec<String>,
    pub(super) available_themes: Vec<String>,
    pub(super) available_states: Vec<String>,
}

#[derive(Deserialize)]
pub(super) struct RawTextDraftPayload {
    pub(super) id: i64,
    pub(super) media_type: String,
    pub(super) content: String,
}

pub(super) struct RenderTestFixture {
    dir: TempDirGuard,
    project_root: PathBuf,
    store: Arc<SqliteStore>,
    pub(super) project_id: ProjectId,
    pub(super) task_id: TaskId,
    pub(super) orch_task_id: TaskId,
}

impl RenderTestFixture {
    pub(super) fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        let dir = TempDirGuard::new(prefix)?;
        let project_root = dir.path.join("project");
        fs::create_dir_all(&project_root)?;
        let store = Arc::new(SqliteStore::open(&dir.path)?);
        let project_id = ProjectId::new(Uuid::new_v4().to_string());
        drop(store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("Render Test"),
            root_path: project_root.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?);
        let task_id = store
            .create_task(
                &NewTask {
                    project_id: project_id.clone(),
                    parent_task_id: None,
                    milestone_id: None,
                    title: String::from("UI Task"),
                    description: String::new(),
                    status: Some(TaskStatus::InProgress),
                    track: Some(TaskTrack::Manual),
                    task_type: None,
                },
                None,
            )?
            .id;
        let orch_task_id = store
            .create_task(
                &NewTask {
                    project_id: project_id.clone(),
                    parent_task_id: None,
                    milestone_id: None,
                    title: String::from("Orch UI Task"),
                    description: String::new(),
                    status: Some(TaskStatus::InProgress),
                    track: Some(TaskTrack::Orchestrated),
                    task_type: None,
                },
                None,
            )?
            .id;
        Ok(Self {
            dir,
            project_root,
            store,
            project_id,
            task_id,
            orch_task_id,
        })
    }

    pub(super) fn write_draft(
        &self,
        task_id: TaskId,
        rel_path: &str,
        bytes: &[u8],
    ) -> Result<DraftId, Box<dyn Error>> {
        let full = self.project_root.join(rel_path);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&full, bytes)?;
        let input = NewBoardDraft::new(DraftKind::Design, "Design", rel_path, "PM")?;
        let created = self.store.create_board_draft(
            DraftTarget::Task(task_id),
            &input,
            &BoardEventActor::user(),
        )?;
        Ok(created.id)
    }

    pub(super) async fn call_get_draft(
        &self,
        actor: &McpPrincipal,
        renderer: Arc<dyn DraftHtmlRenderer>,
        arguments: Value,
    ) -> Result<CallToolResult, Box<dyn Error>> {
        let (bus, tabs_signal) = ChangeHub::new();
        drop(tabs_signal);
        let bus = Arc::new(bus);
        let runtime = crate::subagent_manager::test_support::TestSubagentRuntime::new_with_store(
            &self.dir.path,
            Arc::clone(&self.store),
            Arc::clone(&bus),
        )
        .await?;
        let schedule_notify = tokio::sync::Notify::new();
        let ctx = McpToolContext {
            store: &self.store,
            data_dir: &self.dir.path,
            bus: &bus,
            schedule_notify: &schedule_notify,
            subagents: &runtime.subagents,
            claim_runtime: super::super::test_claim_runtime(&self.store),
            draft_renderer: renderer,
        };
        let outcome =
            match call_tool(&ctx, actor, BoardTool::GetDraft.as_str(), Some(arguments)).await {
                ToolInvocation::Result(result) => Ok(result),
                ToolInvocation::UnknownTool(name) => Err(format!("unknown tool: {name}").into()),
            };
        runtime.shutdown().await;
        outcome
    }
}

pub(super) fn pm_principal(project_id: &ProjectId) -> McpPrincipal {
    McpPrincipal::for_role(
        String::from("jti-pm"),
        McpSubject::ManagerConversation(ConversationId::new(1)),
        project_id.clone(),
        McpRole::ProjectManager,
        String::from("PM"),
    )
}

pub(super) fn coding_principal(project_id: &ProjectId) -> McpPrincipal {
    McpPrincipal::for_role(
        String::from("jti-coding"),
        McpSubject::CodingConversation(ConversationId::new(2)),
        project_id.clone(),
        McpRole::ManualSession,
        String::from("Coding"),
    )
}

pub(super) fn tab_principal(project_id: &ProjectId) -> McpPrincipal {
    McpPrincipal::for_role(
        String::from("jti-tab"),
        McpSubject::Tab(TabId::new("tab-1")),
        project_id.clone(),
        McpRole::ManualSession,
        String::from("Manual Tab"),
    )
}

pub(super) fn orch_principal(project_id: &ProjectId, task_id: TaskId) -> McpPrincipal {
    McpPrincipal::for_role(
        String::from("jti-orch"),
        McpSubject::Tab(TabId::new("tab-orch")),
        project_id.clone(),
        McpRole::OrchestratedAgent,
        String::from("Orchestrated"),
    )
    .with_scoped_task(task_id)
}

pub(super) fn first_text(result: &CallToolResult) -> Result<&str, Box<dyn Error>> {
    match result.content.first() {
        Some(ToolContent::Text { text }) => Ok(text.as_str()),
        _ => Err("missing text content block".into()),
    }
}

pub(super) fn assert_image_block(content: Option<&ToolContent>, expected_bytes: &[u8]) {
    assert!(matches!(
        content,
        Some(ToolContent::Image { data, mime_type })
            if mime_type == "image/png" && *data == BASE64_STANDARD.encode(expected_bytes)
    ));
}
