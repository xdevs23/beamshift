// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use beamshift_core::board::{AuthorKind, BoardStore, NewTask, TaskId, TaskStatus, TaskTrack};
use beamshift_core::board_event::BoardEventKind;
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::ledger::{ConversationId, LedgerStore, ReasoningEffort};
use beamshift_core::mcp_auth::{McpPermission, McpPrincipal, McpRole, McpSubject};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::subagent::{
    NewSubagentRun, SubagentAttenuation, SubagentAttenuationError, SubagentId, SubagentStore,
};
use beamshift_core::task_snippet::{
    MAX_TASK_SNIPPET_CONTENT_CHARS, MAX_TASK_SNIPPET_SOURCE_CHARS, NewTaskSnippet,
    TaskSnippetRejection,
};
use beamshift_core::terminal::TabId;
use beamshift_core::{HarnessId, InvalidHarnessId};
use beamshift_store::{SqliteStore, StoreError, TaskWriteRefusal};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::bus::ChangeHub;
use crate::subagent_manager::test_support::{TestSubagentRuntime, TestSubagentRuntimeError};

use super::snippets::{handle_add_snippet, handle_delete_snippet};
use super::types::{CallToolResult, ToolContent};
use super::{
    BoardTool, McpToolContext, ToolCallError, ToolInvocation, call_tool, handle_get_task,
    list_tools,
};

#[derive(Debug)]
enum SnippetTestError {
    Io(io::Error),
    Store(StoreError),
    Json(serde_json::Error),
    Attenuation(SubagentAttenuationError),
    Snippet(TaskSnippetRejection),
    Tool(ToolCallError),
    Harness(InvalidHarnessId),
    SubagentRuntime(Box<TestSubagentRuntimeError>),
    Unexpected(&'static str),
}

impl fmt::Display for SnippetTestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(formatter),
            Self::Store(err) => err.fmt(formatter),
            Self::Json(err) => err.fmt(formatter),
            Self::Attenuation(err) => err.fmt(formatter),
            Self::Snippet(err) => err.fmt(formatter),
            Self::Tool(err) => err.fmt(formatter),
            Self::Harness(err) => err.fmt(formatter),
            Self::SubagentRuntime(err) => err.fmt(formatter),
            Self::Unexpected(msg) => formatter.write_str(msg),
        }
    }
}

impl Error for SnippetTestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Store(err) => Some(err),
            Self::Json(err) => Some(err),
            Self::Attenuation(err) => Some(err),
            Self::Snippet(err) => Some(err),
            Self::Tool(err) => Some(err),
            Self::Harness(err) => Some(err),
            Self::SubagentRuntime(err) => Some(err.as_ref()),
            Self::Unexpected(_) => None,
        }
    }
}

impl From<io::Error> for SnippetTestError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<StoreError> for SnippetTestError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

impl From<serde_json::Error> for SnippetTestError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err)
    }
}

impl From<SubagentAttenuationError> for SnippetTestError {
    fn from(err: SubagentAttenuationError) -> Self {
        Self::Attenuation(err)
    }
}

impl From<TaskSnippetRejection> for SnippetTestError {
    fn from(err: TaskSnippetRejection) -> Self {
        Self::Snippet(err)
    }
}

impl From<ToolCallError> for SnippetTestError {
    fn from(err: ToolCallError) -> Self {
        Self::Tool(err)
    }
}

impl From<InvalidHarnessId> for SnippetTestError {
    fn from(err: InvalidHarnessId) -> Self {
        Self::Harness(err)
    }
}

impl From<TestSubagentRuntimeError> for SnippetTestError {
    fn from(err: TestSubagentRuntimeError) -> Self {
        Self::SubagentRuntime(Box::new(err))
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
                "failed to clean up snippet MCP test temp directory"
            );
        }
    }
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
struct SnippetPayload {
    id: i64,
    task_id: i64,
    content: String,
    source: String,
    created_at: i64,
}

#[derive(Deserialize)]
struct TaskSnippetsDetailPayload {
    snippets: Vec<SnippetPayload>,
}

struct SnippetFixture {
    dir: TempDirGuard,
    store: Arc<SqliteStore>,
    project_a: ProjectId,
    project_b: ProjectId,
    manual_parent_id: TaskId,
    manual_subtask_id: TaskId,
    manual_sibling_id: TaskId,
    manual_other_id: TaskId,
    orch_parent_id: TaskId,
    orch_subtask_id: TaskId,
    other_project_task_id: TaskId,
}

fn create_test_task(
    store: &SqliteStore,
    project_id: &ProjectId,
    parent_task_id: Option<TaskId>,
    title: &str,
    status: Option<TaskStatus>,
    track: Option<TaskTrack>,
) -> Result<TaskId, SnippetTestError> {
    let task = store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            parent_task_id,
            milestone_id: None,
            title: title.to_owned(),
            description: String::new(),
            status,
            track,
            task_type: None,
        },
        None,
    )?;
    Ok(task.id)
}

fn setup_fixture(prefix: &str) -> Result<SnippetFixture, SnippetTestError> {
    let dir = TempDirGuard::new(prefix)?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let project_a = ProjectId::new("proj-snip-mcp-a");
    let project_b = ProjectId::new("proj-snip-mcp-b");
    let root_a = dir.path.join("repo-a");
    let root_b = dir.path.join("repo-b");
    fs::create_dir_all(&root_a)?;
    fs::create_dir_all(&root_b)?;
    for (id, name, root) in [
        (&project_a, "Project A", &root_a),
        (&project_b, "Project B", &root_b),
    ] {
        drop(store.create_project(&NewProject {
            id: id.clone(),
            name: name.to_owned(),
            root_path: root.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?);
    }

    let manual_parent_id = create_test_task(
        &store,
        &project_a,
        None,
        "Manual Parent",
        Some(TaskStatus::InProgress),
        Some(TaskTrack::Manual),
    )?;
    let manual_subtask_id = create_test_task(
        &store,
        &project_a,
        Some(manual_parent_id),
        "Manual Subtask",
        None,
        None,
    )?;
    let manual_sibling_id = create_test_task(
        &store,
        &project_a,
        Some(manual_parent_id),
        "Manual Sibling",
        None,
        None,
    )?;
    let manual_other_id = create_test_task(
        &store,
        &project_a,
        None,
        "Manual Other",
        Some(TaskStatus::Ready),
        Some(TaskTrack::Manual),
    )?;
    let orch_parent_id = create_test_task(
        &store,
        &project_a,
        None,
        "Orch Parent",
        Some(TaskStatus::InProgress),
        Some(TaskTrack::Orchestrated),
    )?;
    let orch_subtask_id = create_test_task(
        &store,
        &project_a,
        Some(orch_parent_id),
        "Orch Subtask",
        None,
        None,
    )?;
    let other_project_task_id = create_test_task(
        &store,
        &project_b,
        None,
        "Other Project Task",
        Some(TaskStatus::Ready),
        Some(TaskTrack::Manual),
    )?;

    Ok(SnippetFixture {
        dir,
        store,
        project_a,
        project_b,
        manual_parent_id,
        manual_subtask_id,
        manual_sibling_id,
        manual_other_id,
        orch_parent_id,
        orch_subtask_id,
        other_project_task_id,
    })
}

fn principal_for(project_id: &ProjectId, role: McpRole) -> McpPrincipal {
    let (sub, label) = match role {
        McpRole::ProjectManager => (
            McpSubject::ManagerConversation(ConversationId::new(19)),
            "Project Manager",
        ),
        McpRole::ManualSession => (McpSubject::Tab(TabId::new("tab-manual")), "Manual Agent"),
        McpRole::OrchestratedAgent => (
            McpSubject::Tab(TabId::new("tab-orch")),
            "Orchestrated Agent",
        ),
    };
    McpPrincipal::for_role(
        String::from("jti-snippet-test"),
        sub,
        project_id.clone(),
        role,
        String::from(label),
    )
}

fn decode_ok_json<T: DeserializeOwned>(result: CallToolResult) -> Result<T, SnippetTestError> {
    if result.is_error.unwrap_or(false) {
        return Err(SnippetTestError::Unexpected("expected ok tool result"));
    }
    let Some(ToolContent::Text { text }) = result.content.into_iter().next() else {
        return Err(SnippetTestError::Unexpected("expected text tool content"));
    };
    Ok(serde_json::from_str(&text)?)
}

async fn invoke_via_dispatcher(
    fx: &SnippetFixture,
    actor: &McpPrincipal,
    tool: BoardTool,
    args: Value,
) -> Result<CallToolResult, SnippetTestError> {
    let (bus, tabs_signal) = ChangeHub::new();
    drop(tabs_signal);
    let bus = Arc::new(bus);
    let runtime =
        TestSubagentRuntime::new_with_store(&fx.dir.path, Arc::clone(&fx.store), Arc::clone(&bus))
            .await?;
    let schedule_notify = tokio::sync::Notify::new();
    let ctx = McpToolContext {
        store: &fx.store,
        data_dir: &fx.dir.path,
        bus: &bus,
        schedule_notify: &schedule_notify,
        subagents: &runtime.subagents,
        claim_runtime: super::test_claim_runtime(&fx.store),
        draft_renderer: super::test_draft_renderer(&fx.dir.path),
    };
    let invocation = call_tool(&ctx, actor, tool.as_str(), Some(args)).await;
    runtime.shutdown().await;
    match invocation {
        ToolInvocation::Result(result) => Ok(result),
        ToolInvocation::UnknownTool(_) => {
            Err(SnippetTestError::Unexpected("unexpected unknown tool"))
        }
    }
}

fn expect_error_text(result: CallToolResult) -> Result<String, SnippetTestError> {
    if result.is_error != Some(true) {
        return Err(SnippetTestError::Unexpected("expected error tool result"));
    }
    match result.content.into_iter().next() {
        Some(ToolContent::Text { text }) => Ok(text),
        _ => Err(SnippetTestError::Unexpected("expected text error content")),
    }
}

#[test]
fn snippet_tools_visibility_follows_board_snippets_write_permission() -> Result<(), SnippetTestError>
{
    let project_id = ProjectId::new("proj-snip-vis");

    for (role, expected) in [
        (McpRole::ProjectManager, true),
        (McpRole::ManualSession, false),
        (McpRole::OrchestratedAgent, false),
    ] {
        let names: Vec<&str> = list_tools(&principal_for(&project_id, role))
            .into_iter()
            .map(|def| def.name)
            .collect();
        assert_eq!(names.contains(&BoardTool::AddSnippet.as_str()), expected);
        assert_eq!(names.contains(&BoardTool::DeleteSnippet.as_str()), expected);
    }

    let pm = principal_for(&project_id, McpRole::ProjectManager);
    let inherited_sub = pm.attenuate_for_subagent(
        String::from("jti-sub-inherit"),
        SubagentId::new(1),
        "Researcher",
        &SubagentAttenuation::default(),
    )?;
    let inherited_names: Vec<&str> = list_tools(&inherited_sub)
        .into_iter()
        .map(|def| def.name)
        .collect();
    assert!(inherited_names.contains(&BoardTool::AddSnippet.as_str()));
    assert!(inherited_names.contains(&BoardTool::DeleteSnippet.as_str()));

    let narrowed_sub = pm.attenuate_for_subagent(
        String::from("jti-sub-narrow"),
        SubagentId::new(2),
        "Reader",
        &SubagentAttenuation {
            allowed_permissions: Some(BTreeSet::from([McpPermission::BoardTasksRead])),
            ..SubagentAttenuation::default()
        },
    )?;
    let narrowed_names: Vec<&str> = list_tools(&narrowed_sub)
        .into_iter()
        .map(|def| def.name)
        .collect();
    assert!(!narrowed_names.contains(&BoardTool::AddSnippet.as_str()));
    assert!(!narrowed_names.contains(&BoardTool::DeleteSnippet.as_str()));
    Ok(())
}

async fn add_snippet_ok(
    store: &Arc<SqliteStore>,
    actor: &McpPrincipal,
    args: Value,
) -> Result<SnippetPayload, SnippetTestError> {
    decode_ok_json(handle_add_snippet(store, actor, Some(args)).await?)
}

async fn delete_snippet_ok(
    store: &Arc<SqliteStore>,
    actor: &McpPrincipal,
    snippet_id: i64,
) -> Result<SnippetPayload, SnippetTestError> {
    decode_ok_json(
        handle_delete_snippet(store, actor, Some(json!({ "snippet_id": snippet_id }))).await?,
    )
}

async fn get_task_snippets(
    store: &Arc<SqliteStore>,
    actor: &McpPrincipal,
    task_id: TaskId,
) -> Result<Vec<SnippetPayload>, SnippetTestError> {
    let detail: TaskSnippetsDetailPayload = decode_ok_json(
        handle_get_task(store, actor, Some(json!({ "task_id": task_id.as_i64() }))).await?,
    )?;
    Ok(detail.snippets)
}

#[tokio::test]
async fn pm_can_add_view_and_delete_snippets_with_actor_attribution() -> Result<(), SnippetTestError>
{
    let fx = setup_fixture("beamshift-mcp-snippet-crud")?;
    let pm = principal_for(&fx.project_a, McpRole::ProjectManager);
    let task_id = fx.manual_parent_id.as_i64();

    let explicit = add_snippet_ok(
        &fx.store,
        &pm,
        json!({
            "task_id": task_id,
            "content": "Never strip punctuation from user quotes.",
            "source": "  User in chat  ",
        }),
    )
    .await?;
    assert_eq!(explicit.task_id, task_id);
    assert_eq!(
        explicit.content,
        "Never strip punctuation from user quotes."
    );
    assert_eq!(explicit.source, "User in chat");

    let defaulted_omitted = add_snippet_ok(
        &fx.store,
        &pm,
        json!({
            "task_id": task_id,
            "content": "Keep the modal keyboard-accessible.",
        }),
    )
    .await?;
    assert_eq!(defaulted_omitted.source, "PM chat #19");

    let defaulted_blank = add_snippet_ok(
        &fx.store,
        &pm,
        json!({
            "task_id": task_id,
            "content": "Show timestamps in local time.",
            "source": "   ",
        }),
    )
    .await?;
    assert_eq!(defaulted_blank.source, "PM chat #19");

    let listed = get_task_snippets(&fx.store, &pm, fx.manual_parent_id).await?;
    assert_eq!(listed.len(), 3);
    assert_eq!(listed[0], explicit);
    assert_eq!(listed[1], defaulted_omitted);
    assert_eq!(listed[2], defaulted_blank);

    let deleted: SnippetPayload = decode_ok_json(
        handle_delete_snippet(
            &fx.store,
            &pm,
            Some(json!({ "snippet_id": defaulted_omitted.id })),
        )
        .await?,
    )?;
    assert_eq!(deleted, defaulted_omitted);

    let remaining = get_task_snippets(&fx.store, &pm, fx.manual_parent_id).await?;
    assert_eq!(remaining, vec![explicit, defaulted_blank]);

    assert!(matches!(
        handle_delete_snippet(&fx.store, &pm, Some(json!({ "snippet_id": 999_999 }))).await,
        Err(ToolCallError::SnippetNotFound)
    ));

    let snippet_events: Vec<_> = fx
        .store
        .list_board_events_since(&fx.project_a, 0, 100)?
        .into_iter()
        .filter(|event| event.kind == BoardEventKind::SnippetChanged)
        .collect();
    assert_eq!(snippet_events.len(), 4);
    assert!(snippet_events.iter().all(|event| {
        event.actor_kind == AuthorKind::Agent
            && event.actor_label == "Project Manager"
            && event.actor_subject.as_deref() == Some("manager:19")
    }));
    Ok(())
}

#[tokio::test]
async fn snippet_tools_enforce_role_and_permission_boundaries() -> Result<(), SnippetTestError> {
    let fx = setup_fixture("beamshift-mcp-snippet-roles")?;
    let seeded = fx.store.create_task_snippet(
        fx.manual_parent_id,
        &NewTaskSnippet::new(String::from("Existing quote"), "User")?,
        None,
    )?;

    for role in [McpRole::ManualSession, McpRole::OrchestratedAgent] {
        let actor = principal_for(&fx.project_a, role);

        let add_dispatch = invoke_via_dispatcher(
            &fx,
            &actor,
            BoardTool::AddSnippet,
            json!({
                "task_id": fx.manual_parent_id.as_i64(),
                "content": "Should be denied",
            }),
        )
        .await?;
        assert!(expect_error_text(add_dispatch)?.contains("Permission denied"));

        let del_dispatch = invoke_via_dispatcher(
            &fx,
            &actor,
            BoardTool::DeleteSnippet,
            json!({ "snippet_id": seeded.id.as_i64() }),
        )
        .await?;
        assert!(expect_error_text(del_dispatch)?.contains("Permission denied"));

        assert!(matches!(
            handle_add_snippet(
                &fx.store,
                &actor,
                Some(json!({
                    "task_id": fx.manual_parent_id.as_i64(),
                    "content": "Should be denied",
                })),
            )
            .await,
            Err(ToolCallError::MissingPermission(
                McpPermission::BoardSnippetsWrite
            ))
        ));
        assert!(matches!(
            handle_delete_snippet(
                &fx.store,
                &actor,
                Some(json!({ "snippet_id": seeded.id.as_i64() })),
            )
            .await,
            Err(ToolCallError::MissingPermission(
                McpPermission::BoardSnippetsWrite
            ))
        ));
    }

    assert_eq!(fx.store.load_board(&fx.project_a)?.task_snippets.len(), 1);
    Ok(())
}

#[tokio::test]
async fn snippet_tools_enforce_cross_project_isolation() -> Result<(), SnippetTestError> {
    let fx = setup_fixture("beamshift-mcp-snippet-xproj")?;
    let pm_a = principal_for(&fx.project_a, McpRole::ProjectManager);
    let snippet_b = fx.store.create_task_snippet(
        fx.other_project_task_id,
        &NewTaskSnippet::new(String::from("Secret B quote"), "User")?,
        None,
    )?;

    assert!(matches!(
        handle_add_snippet(
            &fx.store,
            &pm_a,
            Some(json!({
                "task_id": fx.other_project_task_id.as_i64(),
                "content": "Cross-project write",
            })),
        )
        .await,
        Err(ToolCallError::Store(StoreError::TaskNotFound { id }))
            if id == fx.other_project_task_id.as_i64()
    ));

    let cross_delete = invoke_via_dispatcher(
        &fx,
        &pm_a,
        BoardTool::DeleteSnippet,
        json!({ "snippet_id": snippet_b.id.as_i64() }),
    )
    .await?;
    let missing_delete = invoke_via_dispatcher(
        &fx,
        &pm_a,
        BoardTool::DeleteSnippet,
        json!({ "snippet_id": 888_888 }),
    )
    .await?;
    assert_eq!(
        expect_error_text(cross_delete)?,
        expect_error_text(missing_delete)?
    );
    assert_eq!(fx.store.load_board(&fx.project_b)?.task_snippets.len(), 1);
    Ok(())
}

#[tokio::test]
async fn snippet_tools_enforce_track_attenuation() -> Result<(), SnippetTestError> {
    let fx = setup_fixture("beamshift-mcp-snippet-track")?;
    let pm = principal_for(&fx.project_a, McpRole::ProjectManager);
    let orch_snippet = fx.store.create_task_snippet(
        fx.orch_subtask_id,
        &NewTaskSnippet::new(String::from("Orch quote"), "User")?,
        None,
    )?;

    let manual_only_sub = pm.attenuate_for_subagent(
        String::from("jti-sub-manual"),
        SubagentId::new(31),
        "Manual Triage",
        &SubagentAttenuation {
            allowed_tracks: Some(BTreeSet::from([TaskTrack::Manual])),
            ..SubagentAttenuation::default()
        },
    )?;
    for blocked_task in [fx.orch_parent_id, fx.orch_subtask_id] {
        assert!(matches!(
            handle_add_snippet(
                &fx.store,
                &manual_only_sub,
                Some(json!({
                    "task_id": blocked_task.as_i64(),
                    "content": "Blocked by effective track",
                })),
            )
            .await,
            Err(ToolCallError::Store(StoreError::TaskWriteRefused(
                TaskWriteRefusal::TrackNotAllowed {
                    id,
                    track: TaskTrack::Orchestrated,
                }
            ))) if id == blocked_task.as_i64()
        ));
    }
    assert!(matches!(
        handle_delete_snippet(
            &fx.store,
            &manual_only_sub,
            Some(json!({ "snippet_id": orch_snippet.id.as_i64() })),
        )
        .await,
        Err(ToolCallError::Store(StoreError::TaskWriteRefused(
            TaskWriteRefusal::TrackNotAllowed {
                id,
                track: TaskTrack::Orchestrated,
            }
        ))) if id == fx.orch_subtask_id.as_i64()
    ));

    let added_manual = add_snippet_ok(
        &fx.store,
        &manual_only_sub,
        json!({
            "task_id": fx.manual_parent_id.as_i64(),
            "content": "Allowed on manual track",
        }),
    )
    .await?;
    assert_eq!(added_manual.source, "");
    Ok(())
}

fn create_scoped_subagent_actor(
    fx: &SnippetFixture,
    jti: &str,
    role: &str,
    scoped_task_id: TaskId,
) -> Result<(McpPrincipal, String), SnippetTestError> {
    let conv = fx.store.create_conversation(&fx.project_a)?;
    let pm = McpPrincipal::for_role(
        format!("{jti}-pm"),
        McpSubject::ManagerConversation(conv.id),
        fx.project_a.clone(),
        McpRole::ProjectManager,
        String::from("Project Manager"),
    );
    let persisted_subagent = fx.store.create_subagent(&NewSubagentRun {
        parent_conversation_id: conv.id,
        parent_subagent_id: None,
        project_id: fx.project_a.clone(),
        role: role.to_owned(),
        task_prompt: String::from("Capture requirement quotes"),
        workspace_subdir: String::new(),
        harness: HarnessId::parse("agy")?,
        model: String::from("test-model"),
        reasoning_effort: ReasoningEffort::High,
        depth: 1,
        review_link: None,
        invocation: None,
    })?;
    let actor = pm.attenuate_for_subagent(
        jti.to_owned(),
        persisted_subagent.id,
        role,
        &SubagentAttenuation {
            scoped_task_id: Some(scoped_task_id),
            ..SubagentAttenuation::default()
        },
    )?;
    Ok((actor, format!("PM chat #{}", conv.id.as_i64())))
}

#[tokio::test]
async fn snippet_tools_enforce_parent_scoped_task_attenuation() -> Result<(), SnippetTestError> {
    let fx = setup_fixture("beamshift-mcp-snippet-parent-scope")?;
    let (parent_scoped_sub, expected_chat_source) = create_scoped_subagent_actor(
        &fx,
        "jti-sub-scoped-parent",
        "Task Helper",
        fx.manual_parent_id,
    )?;
    let other_manual_snippet = fx.store.create_task_snippet(
        fx.manual_other_id,
        &NewTaskSnippet::new(String::from("Other manual quote"), "User")?,
        None,
    )?;

    assert!(matches!(
        handle_add_snippet(
            &fx.store,
            &parent_scoped_sub,
            Some(json!({
                "task_id": fx.manual_other_id.as_i64(),
                "content": "Out of scope write",
            })),
        )
        .await,
        Err(ToolCallError::Store(StoreError::TaskNotFound { id }))
            if id == fx.manual_other_id.as_i64()
    ));
    let out_of_scope_add = invoke_via_dispatcher(
        &fx,
        &parent_scoped_sub,
        BoardTool::AddSnippet,
        json!({
            "task_id": fx.manual_other_id.as_i64(),
            "content": "Out of scope write",
        }),
    )
    .await?;
    let missing_task_add = invoke_via_dispatcher(
        &fx,
        &parent_scoped_sub,
        BoardTool::AddSnippet,
        json!({
            "task_id": 999_999,
            "content": "Missing task write",
        }),
    )
    .await?;
    assert_eq!(
        expect_error_text(out_of_scope_add)?,
        expect_error_text(missing_task_add)?
    );

    assert!(matches!(
        handle_delete_snippet(
            &fx.store,
            &parent_scoped_sub,
            Some(json!({ "snippet_id": other_manual_snippet.id.as_i64() })),
        )
        .await,
        Err(ToolCallError::SnippetNotFound)
    ));

    let added_on_parent = add_snippet_ok(
        &fx.store,
        &parent_scoped_sub,
        json!({
            "task_id": fx.manual_parent_id.as_i64(),
            "content": "Allowed on scoped parent",
        }),
    )
    .await?;
    assert_eq!(added_on_parent.source, expected_chat_source);
    let added_on_subtask = add_snippet_ok(
        &fx.store,
        &parent_scoped_sub,
        json!({
            "task_id": fx.manual_subtask_id.as_i64(),
            "content": "Allowed on scoped subtask",
            "source": "   ",
        }),
    )
    .await?;
    assert_eq!(added_on_subtask.source, expected_chat_source);

    let removed_on_parent =
        delete_snippet_ok(&fx.store, &parent_scoped_sub, added_on_parent.id).await?;
    assert_eq!(removed_on_parent, added_on_parent);
    let removed_on_subtask =
        delete_snippet_ok(&fx.store, &parent_scoped_sub, added_on_subtask.id).await?;
    assert_eq!(removed_on_subtask, added_on_subtask);

    let remaining_ids: Vec<_> = fx
        .store
        .load_board(&fx.project_a)?
        .task_snippets
        .into_iter()
        .map(|snippet| snippet.id)
        .collect();
    assert_eq!(remaining_ids, vec![other_manual_snippet.id]);
    Ok(())
}

#[tokio::test]
async fn snippet_tools_enforce_subtask_scoped_task_attenuation() -> Result<(), SnippetTestError> {
    let fx = setup_fixture("beamshift-mcp-snippet-subtask-scope")?;
    let (subtask_scoped_sub, expected_chat_source) = create_scoped_subagent_actor(
        &fx,
        "jti-sub-scoped-child",
        "Subtask Helper",
        fx.manual_subtask_id,
    )?;
    let other_manual_snippet = fx.store.create_task_snippet(
        fx.manual_other_id,
        &NewTaskSnippet::new(String::from("Other manual quote"), "User")?,
        None,
    )?;
    let sibling_manual_snippet = fx.store.create_task_snippet(
        fx.manual_sibling_id,
        &NewTaskSnippet::new(String::from("Sibling quote"), "User")?,
        None,
    )?;

    for blocked_task in [fx.manual_sibling_id, fx.manual_other_id] {
        assert!(matches!(
            handle_add_snippet(
                &fx.store,
                &subtask_scoped_sub,
                Some(json!({
                    "task_id": blocked_task.as_i64(),
                    "content": "Out of subtask scope",
                })),
            )
            .await,
            Err(ToolCallError::Store(StoreError::TaskNotFound { id }))
                if id == blocked_task.as_i64()
        ));
    }
    for blocked_snippet in [sibling_manual_snippet.id, other_manual_snippet.id] {
        assert!(matches!(
            handle_delete_snippet(
                &fx.store,
                &subtask_scoped_sub,
                Some(json!({ "snippet_id": blocked_snippet.as_i64() })),
            )
            .await,
            Err(ToolCallError::SnippetNotFound)
        ));
    }

    let child_self_snippet = add_snippet_ok(
        &fx.store,
        &subtask_scoped_sub,
        json!({
            "task_id": fx.manual_subtask_id.as_i64(),
            "content": "Allowed on own subtask",
        }),
    )
    .await?;
    assert_eq!(child_self_snippet.source, expected_chat_source);
    let child_parent_snippet = add_snippet_ok(
        &fx.store,
        &subtask_scoped_sub,
        json!({
            "task_id": fx.manual_parent_id.as_i64(),
            "content": "Allowed on subtask parent",
        }),
    )
    .await?;
    assert_eq!(child_parent_snippet.source, expected_chat_source);

    let removed_child_self =
        delete_snippet_ok(&fx.store, &subtask_scoped_sub, child_self_snippet.id).await?;
    assert_eq!(removed_child_self, child_self_snippet);
    let removed_child_parent =
        delete_snippet_ok(&fx.store, &subtask_scoped_sub, child_parent_snippet.id).await?;
    assert_eq!(removed_child_parent, child_parent_snippet);

    let remaining_ids: Vec<_> = fx
        .store
        .load_board(&fx.project_a)?
        .task_snippets
        .into_iter()
        .map(|snippet| snippet.id)
        .collect();
    assert_eq!(
        remaining_ids,
        vec![sibling_manual_snippet.id, other_manual_snippet.id]
    );
    Ok(())
}

#[tokio::test]
async fn add_snippet_validates_content_and_source_limits() -> Result<(), SnippetTestError> {
    let fx = setup_fixture("beamshift-mcp-snippet-validate")?;
    let pm = principal_for(&fx.project_a, McpRole::ProjectManager);

    assert!(matches!(
        handle_add_snippet(
            &fx.store,
            &pm,
            Some(json!({
                "task_id": fx.manual_parent_id.as_i64(),
                "content": "   \n\t  ",
            })),
        )
        .await,
        Err(ToolCallError::Snippet(TaskSnippetRejection::ContentBlank))
    ));

    let too_long_content = "x".repeat(MAX_TASK_SNIPPET_CONTENT_CHARS + 1);
    assert!(matches!(
        handle_add_snippet(
            &fx.store,
            &pm,
            Some(json!({
                "task_id": fx.manual_parent_id.as_i64(),
                "content": too_long_content,
            })),
        )
        .await,
        Err(ToolCallError::Snippet(TaskSnippetRejection::ContentTooLong))
    ));

    let too_long_source = "s".repeat(MAX_TASK_SNIPPET_SOURCE_CHARS + 1);
    assert!(matches!(
        handle_add_snippet(
            &fx.store,
            &pm,
            Some(json!({
                "task_id": fx.manual_parent_id.as_i64(),
                "content": "Valid quote",
                "source": too_long_source,
            })),
        )
        .await,
        Err(ToolCallError::Snippet(TaskSnippetRejection::SourceTooLong))
    ));

    assert!(fx.store.load_board(&fx.project_a)?.task_snippets.is_empty());
    Ok(())
}

#[tokio::test]
async fn mcp_add_and_delete_snippet_publish_board_change_for_project()
-> Result<(), SnippetTestError> {
    let fx = setup_fixture("beamshift-mcp-snippet-bus")?;
    let pm = principal_for(&fx.project_a, McpRole::ProjectManager);
    let (bus, tabs_signal) = ChangeHub::new();
    drop(tabs_signal);
    let bus = Arc::new(bus);
    let (mut rx, _) = bus.attach(None);
    let runtime =
        TestSubagentRuntime::new_with_store(&fx.dir.path, Arc::clone(&fx.store), Arc::clone(&bus))
            .await?;
    let schedule_notify = tokio::sync::Notify::new();
    let ctx = McpToolContext {
        store: &fx.store,
        data_dir: &fx.dir.path,
        bus: &bus,
        schedule_notify: &schedule_notify,
        subagents: &runtime.subagents,
        claim_runtime: super::test_claim_runtime(&fx.store),
        draft_renderer: super::test_draft_renderer(&fx.dir.path),
    };
    let expected = ChangeSignal::for_project(ChangeTopic::Board, fx.project_a.clone());

    let invalid = call_tool(
        &ctx,
        &pm,
        BoardTool::AddSnippet.as_str(),
        Some(json!({
            "task_id": fx.manual_parent_id.as_i64(),
            "content": "   ",
        })),
    )
    .await;
    let ToolInvocation::Result(invalid_result) = invalid else {
        runtime.shutdown().await;
        return Err(SnippetTestError::Unexpected("unexpected unknown tool"));
    };
    assert_eq!(invalid_result.is_error, Some(true));
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));

    let added = call_tool(
        &ctx,
        &pm,
        BoardTool::AddSnippet.as_str(),
        Some(json!({
            "task_id": fx.manual_parent_id.as_i64(),
            "content": "Broadcast every board snippet write.",
        })),
    )
    .await;
    let ToolInvocation::Result(added_result) = added else {
        runtime.shutdown().await;
        return Err(SnippetTestError::Unexpected("unexpected unknown tool"));
    };
    let created: SnippetPayload = decode_ok_json(added_result)?;
    let add_signal = rx
        .try_recv()
        .map_err(|_| SnippetTestError::Unexpected("expected board change signal on add_snippet"))?;
    assert_eq!(add_signal.event, expected);
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));

    let deleted = call_tool(
        &ctx,
        &pm,
        BoardTool::DeleteSnippet.as_str(),
        Some(json!({ "snippet_id": created.id })),
    )
    .await;
    let ToolInvocation::Result(deleted_result) = deleted else {
        runtime.shutdown().await;
        return Err(SnippetTestError::Unexpected("unexpected unknown tool"));
    };
    let removed: SnippetPayload = decode_ok_json(deleted_result)?;
    assert_eq!(removed.id, created.id);
    let del_signal = rx.try_recv().map_err(|_| {
        SnippetTestError::Unexpected("expected board change signal on delete_snippet")
    })?;
    assert_eq!(del_signal.event, expected);
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));

    runtime.shutdown().await;
    Ok(())
}
