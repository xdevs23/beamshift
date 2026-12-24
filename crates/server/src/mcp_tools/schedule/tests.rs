// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::fs;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::ledger::{ConversationId, LedgerStore};
use beamshift_core::mcp_auth::{McpPermission, McpPrincipal, McpRole, McpSubject};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::schedule::{
    DEFAULT_VM_TIMEZONE, MAX_ACTIVE_SCHEDULES_PER_CONVERSATION, MisfirePolicy, NewSchedule,
    OverlapPolicy, ScheduleAction, ScheduleOwner, ScheduleStatus, ScheduleStore, ScheduleTrigger,
};
use beamshift_core::terminal::TabId;
use beamshift_ledger::bus::{AttachOutcome, PushEnvelope};
use beamshift_store::{SqliteStore, StoreError};
use futures_util::FutureExt;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::futures::OwnedNotified;
use tokio::sync::{Notify, mpsc};
use uuid::Uuid;

use crate::bus::ChangeHub;
use crate::mcp_tools::types::{CallToolResult, ToolContent};
use crate::mcp_tools::{
    BoardTool, McpToolContext, ToolCallError, ToolInvocation, call_tool, list_tools,
};

use super::{
    ScheduleToolError, handle_schedule_cancel, handle_schedule_create, handle_schedule_list,
    handle_schedule_update,
};

#[derive(Debug)]
enum ScheduleMcpTestError {
    Io(std::io::Error),
    Store(StoreError),
    Json(serde_json::Error),
    Clock(std::time::SystemTimeError),
    TimeRange(std::num::TryFromIntError),
    SubagentRuntime(crate::subagent_manager::test_support::TestSubagentRuntimeError),
    UnexpectedInvocation,
    MissingTextContent,
    MissingBusSignal,
}

impl fmt::Display for ScheduleMcpTestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(formatter),
            Self::Store(err) => err.fmt(formatter),
            Self::Json(err) => err.fmt(formatter),
            Self::Clock(err) => err.fmt(formatter),
            Self::TimeRange(err) => err.fmt(formatter),
            Self::SubagentRuntime(err) => err.fmt(formatter),
            Self::UnexpectedInvocation => formatter.write_str("expected ToolInvocation::Result"),
            Self::MissingTextContent => formatter.write_str("missing text content in tool result"),
            Self::MissingBusSignal => formatter.write_str("expected ChangeTopic::Schedules signal"),
        }
    }
}

impl Error for ScheduleMcpTestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Store(err) => Some(err),
            Self::Json(err) => Some(err),
            Self::Clock(err) => Some(err),
            Self::TimeRange(err) => Some(err),
            Self::SubagentRuntime(err) => Some(err),
            Self::UnexpectedInvocation | Self::MissingTextContent | Self::MissingBusSignal => None,
        }
    }
}

impl From<std::io::Error> for ScheduleMcpTestError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<StoreError> for ScheduleMcpTestError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

impl From<serde_json::Error> for ScheduleMcpTestError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err)
    }
}

impl From<std::time::SystemTimeError> for ScheduleMcpTestError {
    fn from(err: std::time::SystemTimeError) -> Self {
        Self::Clock(err)
    }
}

impl From<std::num::TryFromIntError> for ScheduleMcpTestError {
    fn from(err: std::num::TryFromIntError) -> Self {
        Self::TimeRange(err)
    }
}

impl From<crate::subagent_manager::test_support::TestSubagentRuntimeError>
    for ScheduleMcpTestError
{
    fn from(err: crate::subagent_manager::test_support::TestSubagentRuntimeError) -> Self {
        Self::SubagentRuntime(err)
    }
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
                "failed to clean up schedule mcp test temp directory"
            );
        }
    }
}

struct ScheduleFixture {
    dir: TempDirGuard,
    store: Arc<SqliteStore>,
    project_id: ProjectId,
    conv_a: ConversationId,
    conv_b: ConversationId,
    bus: Arc<ChangeHub>,
    bus_rx: mpsc::Receiver<PushEnvelope<ChangeSignal>>,
    schedule_notify: Arc<Notify>,
    subagent_runtime: crate::subagent_manager::test_support::TestSubagentRuntime,
}

impl ScheduleFixture {
    async fn new(prefix: &str) -> Result<Self, ScheduleMcpTestError> {
        let dir = TempDirGuard::new(prefix)?;
        let store = Arc::new(SqliteStore::open(&dir.path)?);
        let project_id = ProjectId::new("proj-sched-mcp");
        drop(store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("Schedule MCP Project"),
            root_path: dir.path.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?);
        let conv_a = store.create_conversation(&project_id)?.id;
        let conv_b = store.create_conversation(&project_id)?.id;
        let (bus, tabs_signal) = ChangeHub::new();
        drop(tabs_signal);
        let bus = Arc::new(bus);
        let (bus_rx, attach_outcome) = bus.attach(None);
        assert_eq!(attach_outcome, AttachOutcome::Replayed { count: 0 });
        let subagent_runtime =
            crate::subagent_manager::test_support::TestSubagentRuntime::new_with_store(
                &dir.path,
                Arc::clone(&store),
                Arc::clone(&bus),
            )
            .await?;
        Ok(Self {
            dir,
            store,
            project_id,
            conv_a,
            conv_b,
            bus,
            bus_rx,
            schedule_notify: Arc::new(Notify::new()),
            subagent_runtime,
        })
    }

    fn ctx(&self) -> McpToolContext<'_> {
        McpToolContext {
            store: &self.store,
            data_dir: &self.dir.path,
            bus: &self.bus,
            schedule_notify: &self.schedule_notify,
            subagents: &self.subagent_runtime.subagents,
            claim_runtime: crate::task_claims::ClaimLivenessRuntime::Live {
                store: &self.store,
                manager_vms: None,
                daemon: None,
            },
        }
    }

    fn manager_principal(&self, conversation_id: ConversationId) -> McpPrincipal {
        McpPrincipal::for_role(
            format!("jti-pm-{}", conversation_id.as_i64()),
            McpSubject::ManagerConversation(conversation_id),
            self.project_id.clone(),
            McpRole::ProjectManager,
            String::from("Project Manager"),
        )
    }

    async fn call_ok<T: serde::de::DeserializeOwned>(
        &self,
        actor: &McpPrincipal,
        tool: BoardTool,
        args: Value,
    ) -> Result<T, ScheduleMcpTestError> {
        let ctx = self.ctx();
        let ToolInvocation::Result(result) =
            call_tool(&ctx, actor, tool.as_str(), Some(args)).await
        else {
            return Err(ScheduleMcpTestError::UnexpectedInvocation);
        };
        assert_ne!(result.is_error, Some(true));
        decode_text_json(result)
    }

    async fn call_err(
        &self,
        actor: &McpPrincipal,
        tool: BoardTool,
        args: Value,
    ) -> Result<String, ScheduleMcpTestError> {
        let ctx = self.ctx();
        let ToolInvocation::Result(result) =
            call_tool(&ctx, actor, tool.as_str(), Some(args)).await
        else {
            return Err(ScheduleMcpTestError::UnexpectedInvocation);
        };
        assert_eq!(result.is_error, Some(true));
        extract_text(result)
    }

    fn assert_schedules_topic_published(&mut self) -> Result<(), ScheduleMcpTestError> {
        let envelope = self
            .bus_rx
            .try_recv()
            .map_err(|_| ScheduleMcpTestError::MissingBusSignal)?;
        assert_eq!(envelope.event.topic, ChangeTopic::Schedules);
        Ok(())
    }

    fn assert_no_bus_signal(&mut self) {
        assert!(self.bus_rx.try_recv().is_err());
    }

    fn arm_notify(&self) -> NotifyProbe {
        NotifyProbe::arm(&self.schedule_notify)
    }
}

struct NotifyProbe {
    notified: Pin<Box<OwnedNotified>>,
}

impl NotifyProbe {
    fn arm(notify: &Arc<Notify>) -> Self {
        let mut notified = Box::pin(Arc::clone(notify).notified_owned());
        assert!(!notified.as_mut().enable());
        Self { notified }
    }

    fn assert_notified(mut self) {
        assert!(self.notified.as_mut().now_or_never().is_some());
    }

    fn assert_not_notified(mut self) {
        assert!(self.notified.as_mut().now_or_never().is_none());
    }
}

fn decode_text_json<T: serde::de::DeserializeOwned>(
    result: CallToolResult,
) -> Result<T, ScheduleMcpTestError> {
    let text = extract_text(result)?;
    Ok(serde_json::from_str(&text)?)
}

fn extract_text(result: CallToolResult) -> Result<String, ScheduleMcpTestError> {
    let Some(ToolContent::Text { text }) = result.content.into_iter().next() else {
        return Err(ScheduleMcpTestError::MissingTextContent);
    };
    Ok(text)
}

fn now_millis() -> Result<i64, ScheduleMcpTestError> {
    let millis = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    Ok(i64::try_from(millis)?)
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum TriggerPayload {
    Once { fire_at: i64 },
    Interval { every_secs: u64 },
    Cron { expr: String, timezone: String },
}

#[derive(Debug, Deserialize)]
struct SchedulePayload {
    id: i64,
    label: Option<String>,
    prompt: String,
    trigger: TriggerPayload,
    misfire_policy: String,
    overlap_policy: String,
    status: String,
    max_fires: Option<u32>,
    next_fire_at: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct ScheduleListPayload {
    schedules: Vec<SchedulePayload>,
}

#[derive(Debug, Deserialize)]
struct ScheduleCancelPayload {
    id: i64,
    label: Option<String>,
    deleted: bool,
}

const SCHEDULE_TOOLS: [BoardTool; 4] = [
    BoardTool::ScheduleCreate,
    BoardTool::ScheduleList,
    BoardTool::ScheduleUpdate,
    BoardTool::ScheduleCancel,
];

#[tokio::test]
async fn schedule_tools_visible_and_callable_only_for_project_manager_conversation()
-> Result<(), ScheduleMcpTestError> {
    let fx = ScheduleFixture::new("beamshift-mcp-sched-vis").await?;
    let pm = fx.manager_principal(fx.conv_a);

    let pm_names: Vec<&str> = list_tools(&pm).into_iter().map(|def| def.name).collect();
    for tool in SCHEDULE_TOOLS {
        assert!(tool.is_visible_to(&pm));
        assert!(pm_names.contains(&tool.as_str()));
    }

    let mut pm_without_perm = pm.clone();
    assert!(
        pm_without_perm
            .permissions
            .remove(&McpPermission::SchedulesManageOwn)
    );

    let denied_actors = [
        McpPrincipal::for_role(
            String::from("jti-manual"),
            McpSubject::Tab(TabId::new("tab-1")),
            fx.project_id.clone(),
            McpRole::ManualSession,
            String::from("Manual"),
        ),
        McpPrincipal::for_role(
            String::from("jti-orch"),
            McpSubject::Tab(TabId::new("tab-2")),
            fx.project_id.clone(),
            McpRole::OrchestratedAgent,
            String::from("Worker"),
        ),
        McpPrincipal::for_role(
            String::from("jti-pm-tab"),
            McpSubject::Tab(TabId::new("tab-3")),
            fx.project_id.clone(),
            McpRole::ProjectManager,
            String::from("PM Tab"),
        ),
        McpPrincipal::for_role(
            String::from("jti-pm-vm"),
            McpSubject::Vm(String::from("vm-9")),
            fx.project_id.clone(),
            McpRole::ProjectManager,
            String::from("PM VM"),
        ),
        pm_without_perm,
    ];

    for actor in &denied_actors {
        let visible_names: Vec<&str> = list_tools(actor).into_iter().map(|def| def.name).collect();
        for tool in SCHEDULE_TOOLS {
            assert!(!tool.is_visible_to(actor));
            assert!(!visible_names.contains(&tool.as_str()));
            let err = fx.call_err(actor, tool, json!({})).await?;
            assert!(err.contains("Permission denied"));
        }
    }

    let pm_vm = &denied_actors[3];
    let ctx = fx.ctx();
    assert!(matches!(
        handle_schedule_create(&ctx, pm_vm, Some(json!({}))).await,
        Err(ToolCallError::Schedule(
            ScheduleToolError::RequiresManagerSession
        ))
    ));
    assert!(matches!(
        handle_schedule_list(&ctx, pm_vm, Some(json!({}))).await,
        Err(ToolCallError::Schedule(
            ScheduleToolError::RequiresManagerSession
        ))
    ));
    assert!(matches!(
        handle_schedule_update(&ctx, pm_vm, Some(json!({}))).await,
        Err(ToolCallError::Schedule(
            ScheduleToolError::RequiresManagerSession
        ))
    ));
    assert!(matches!(
        handle_schedule_cancel(&ctx, pm_vm, Some(json!({}))).await,
        Err(ToolCallError::Schedule(
            ScheduleToolError::RequiresManagerSession
        ))
    ));

    let bad_status_err = handle_schedule_list(&ctx, &pm, Some(json!({ "status": "bogus" }))).await;
    let Err(tool_err) = bad_status_err else {
        return Err(ScheduleMcpTestError::UnexpectedInvocation);
    };
    let schedule_err = tool_err
        .source()
        .ok_or(ScheduleMcpTestError::UnexpectedInvocation)?;
    assert!(schedule_err.source().is_some());

    let manual = &denied_actors[0];
    assert!(matches!(
        handle_schedule_list(&ctx, manual, Some(json!({}))).await,
        Err(ToolCallError::MissingPermission(
            McpPermission::SchedulesManageOwn
        ))
    ));
    Ok(())
}

#[tokio::test]
async fn schedule_create_accepts_cron_utc_default_iana_tz_interval_and_once_and_signals()
-> Result<(), ScheduleMcpTestError> {
    let mut fx = ScheduleFixture::new("beamshift-mcp-sched-create").await?;
    let pm = fx.manager_principal(fx.conv_a);

    let probe_create = fx.arm_notify();
    let cron_utc: SchedulePayload = fx
        .call_ok(
            &pm,
            BoardTool::ScheduleCreate,
            json!({
                "label": "Hourly UTC",
                "prompt": "Check release queue",
                "trigger": { "kind": "cron", "expr": "0 * * * *" }
            }),
        )
        .await?;
    assert_eq!(cron_utc.label.as_deref(), Some("Hourly UTC"));
    assert_eq!(cron_utc.prompt, "Check release queue");
    assert_eq!(
        cron_utc.trigger,
        TriggerPayload::Cron {
            expr: String::from("0 * * * *"),
            timezone: String::from(DEFAULT_VM_TIMEZONE),
        }
    );
    assert_eq!(cron_utc.misfire_policy, MisfirePolicy::FireOnce.as_str());
    assert_eq!(cron_utc.overlap_policy, OverlapPolicy::Coalesce.as_str());
    assert_eq!(cron_utc.status, ScheduleStatus::Active.as_str());
    assert!(cron_utc.next_fire_at.is_some());
    fx.assert_schedules_topic_published()?;
    probe_create.assert_notified();

    let probe_tz = fx.arm_notify();
    let cron_berlin: SchedulePayload = fx
        .call_ok(
            &pm,
            BoardTool::ScheduleCreate,
            json!({
                "label": "Morning Berlin",
                "prompt": "Prepare daily summary",
                "trigger": { "kind": "cron", "expr": "30 8 * * 1-5", "timezone": "Europe/Berlin" },
                "misfire_policy": "skip",
                "overlap_policy": "skip_if_busy",
                "max_fires": 5
            }),
        )
        .await?;
    assert_eq!(
        cron_berlin.trigger,
        TriggerPayload::Cron {
            expr: String::from("30 8 * * 1-5"),
            timezone: String::from("Europe/Berlin"),
        }
    );
    assert_eq!(cron_berlin.misfire_policy, MisfirePolicy::Skip.as_str());
    assert_eq!(
        cron_berlin.overlap_policy,
        OverlapPolicy::SkipIfBusy.as_str()
    );
    assert_eq!(cron_berlin.max_fires, Some(5));
    fx.assert_schedules_topic_published()?;
    probe_tz.assert_notified();

    let probe_interval = fx.arm_notify();
    let interval: SchedulePayload = fx
        .call_ok(
            &pm,
            BoardTool::ScheduleCreate,
            json!({
                "prompt": "Poll build health",
                "trigger": { "kind": "interval", "every_secs": 120 }
            }),
        )
        .await?;
    assert_eq!(
        interval.trigger,
        TriggerPayload::Interval { every_secs: 120 }
    );
    fx.assert_schedules_topic_published()?;
    probe_interval.assert_notified();

    let probe_once = fx.arm_notify();
    let future_ms = now_millis()? + 600_000;
    let once: SchedulePayload = fx
        .call_ok(
            &pm,
            BoardTool::ScheduleCreate,
            json!({
                "label": "One-shot check",
                "prompt": "Confirm deployment finished",
                "trigger": { "kind": "once", "fire_at": future_ms }
            }),
        )
        .await?;
    assert_eq!(once.trigger, TriggerPayload::Once { fire_at: future_ms });
    fx.assert_schedules_topic_published()?;
    probe_once.assert_notified();

    let probe_list = fx.arm_notify();
    let listed: ScheduleListPayload = fx.call_ok(&pm, BoardTool::ScheduleList, json!({})).await?;
    assert_eq!(listed.schedules.len(), 4);
    fx.assert_no_bus_signal();
    probe_list.assert_not_notified();
    Ok(())
}

#[tokio::test]
async fn schedule_update_and_cancel_mutate_filter_and_signal_scheduler()
-> Result<(), ScheduleMcpTestError> {
    let mut fx = ScheduleFixture::new("beamshift-mcp-sched-mut").await?;
    let pm = fx.manager_principal(fx.conv_a);

    let probe_first = fx.arm_notify();
    let first: SchedulePayload = fx
        .call_ok(
            &pm,
            BoardTool::ScheduleCreate,
            json!({
                "label": "Hourly UTC",
                "prompt": "Check release queue",
                "trigger": { "kind": "cron", "expr": "0 * * * *" }
            }),
        )
        .await?;
    fx.assert_schedules_topic_published()?;
    probe_first.assert_notified();

    let probe_second = fx.arm_notify();
    let second: SchedulePayload = fx
        .call_ok(
            &pm,
            BoardTool::ScheduleCreate,
            json!({
                "label": "One-shot check",
                "prompt": "Confirm deployment finished",
                "trigger": { "kind": "once", "fire_at": now_millis()? + 600_000 }
            }),
        )
        .await?;
    fx.assert_schedules_topic_published()?;
    probe_second.assert_notified();

    let probe_pause = fx.arm_notify();
    let paused: SchedulePayload = fx
        .call_ok(
            &pm,
            BoardTool::ScheduleUpdate,
            json!({
                "schedule_id": first.id,
                "label": null,
                "prompt": "Updated prompt",
                "status": "pause"
            }),
        )
        .await?;
    assert_eq!(paused.label, None);
    assert_eq!(paused.prompt, "Updated prompt");
    assert_eq!(paused.status, ScheduleStatus::Paused.as_str());
    assert_eq!(paused.next_fire_at, None);
    fx.assert_schedules_topic_published()?;
    probe_pause.assert_notified();

    let paused_list: ScheduleListPayload = fx
        .call_ok(&pm, BoardTool::ScheduleList, json!({ "status": "paused" }))
        .await?;
    assert_eq!(paused_list.schedules.len(), 1);
    assert_eq!(paused_list.schedules[0].id, first.id);

    let probe_resume = fx.arm_notify();
    let resumed: SchedulePayload = fx
        .call_ok(
            &pm,
            BoardTool::ScheduleUpdate,
            json!({
                "schedule_id": first.id,
                "status": "resume"
            }),
        )
        .await?;
    assert_eq!(resumed.status, ScheduleStatus::Active.as_str());
    assert!(resumed.next_fire_at.is_some());
    fx.assert_schedules_topic_published()?;
    probe_resume.assert_notified();

    let probe_cancel = fx.arm_notify();
    let canceled: ScheduleCancelPayload = fx
        .call_ok(
            &pm,
            BoardTool::ScheduleCancel,
            json!({ "schedule_id": second.id }),
        )
        .await?;
    assert_eq!(canceled.id, second.id);
    assert_eq!(canceled.label.as_deref(), Some("One-shot check"));
    assert!(canceled.deleted);
    fx.assert_schedules_topic_published()?;
    probe_cancel.assert_notified();

    let after_cancel: ScheduleListPayload =
        fx.call_ok(&pm, BoardTool::ScheduleList, json!({})).await?;
    assert_eq!(after_cancel.schedules.len(), 1);
    assert_eq!(after_cancel.schedules[0].id, first.id);
    Ok(())
}

#[tokio::test]
async fn schedule_update_noop_skips_bus_and_scheduler_notify() -> Result<(), ScheduleMcpTestError> {
    let mut fx = ScheduleFixture::new("beamshift-mcp-sched-noop").await?;
    let pm = fx.manager_principal(fx.conv_a);

    let probe_create = fx.arm_notify();
    let created: SchedulePayload = fx
        .call_ok(
            &pm,
            BoardTool::ScheduleCreate,
            json!({
                "label": "Hourly UTC",
                "prompt": "Check release queue",
                "trigger": { "kind": "cron", "expr": "0 * * * *" }
            }),
        )
        .await?;
    fx.assert_schedules_topic_published()?;
    probe_create.assert_notified();

    let probe_noop_label = fx.arm_notify();
    let same_label: SchedulePayload = fx
        .call_ok(
            &pm,
            BoardTool::ScheduleUpdate,
            json!({
                "schedule_id": created.id,
                "label": "Hourly UTC"
            }),
        )
        .await?;
    assert_eq!(same_label.label.as_deref(), Some("Hourly UTC"));
    fx.assert_no_bus_signal();
    probe_noop_label.assert_not_notified();

    let probe_pause = fx.arm_notify();
    let paused: SchedulePayload = fx
        .call_ok(
            &pm,
            BoardTool::ScheduleUpdate,
            json!({
                "schedule_id": created.id,
                "status": "pause"
            }),
        )
        .await?;
    assert_eq!(paused.status, ScheduleStatus::Paused.as_str());
    fx.assert_schedules_topic_published()?;
    probe_pause.assert_notified();

    let probe_noop_pause = fx.arm_notify();
    let still_paused: SchedulePayload = fx
        .call_ok(
            &pm,
            BoardTool::ScheduleUpdate,
            json!({
                "schedule_id": created.id,
                "status": "pause"
            }),
        )
        .await?;
    assert_eq!(still_paused.status, ScheduleStatus::Paused.as_str());
    fx.assert_no_bus_signal();
    probe_noop_pause.assert_not_notified();
    Ok(())
}

#[tokio::test]
async fn schedule_tools_isolate_foreign_conversation_and_project_schedules()
-> Result<(), ScheduleMcpTestError> {
    let mut fx = ScheduleFixture::new("beamshift-mcp-sched-iso").await?;
    let pm_a = fx.manager_principal(fx.conv_a);
    let pm_b = fx.manager_principal(fx.conv_b);

    let conv_b_sched = fx.store.create_schedule(&NewSchedule {
        owner: ScheduleOwner::Conversation {
            project_id: fx.project_id.clone(),
            conversation_id: fx.conv_b,
        },
        label: Some(String::from("Conv B private")),
        trigger: ScheduleTrigger::Interval { every_secs: 180 },
        action: ScheduleAction::WakeManagerConversation {
            conversation_id: fx.conv_b,
            prompt: String::from("Wake B"),
        },
        misfire_policy: MisfirePolicy::FireOnce,
        overlap_policy: OverlapPolicy::Coalesce,
        max_fires: None,
    })?;

    let project_sched = fx.store.create_schedule(&NewSchedule {
        owner: ScheduleOwner::Project(fx.project_id.clone()),
        label: Some(String::from("Project level")),
        trigger: ScheduleTrigger::Interval { every_secs: 300 },
        action: ScheduleAction::StartManagerConversation {
            project_id: fx.project_id.clone(),
            prompt: String::from("Start weekly review"),
            harness: None,
            model: None,
            reasoning_effort: None,
        },
        misfire_policy: MisfirePolicy::Skip,
        overlap_policy: OverlapPolicy::SkipIfBusy,
        max_fires: None,
    })?;

    let listed_a: ScheduleListPayload = fx
        .call_ok(&pm_a, BoardTool::ScheduleList, json!({}))
        .await?;
    assert!(listed_a.schedules.is_empty());

    let listed_b: ScheduleListPayload = fx
        .call_ok(&pm_b, BoardTool::ScheduleList, json!({}))
        .await?;
    assert_eq!(listed_b.schedules.len(), 1);
    assert_eq!(listed_b.schedules[0].id, conv_b_sched.id.as_i64());

    for foreign_id in [conv_b_sched.id.as_i64(), project_sched.id.as_i64(), 999_999] {
        let probe_update = fx.arm_notify();
        let update_err = fx
            .call_err(
                &pm_a,
                BoardTool::ScheduleUpdate,
                json!({ "schedule_id": foreign_id, "status": "pause" }),
            )
            .await?;
        assert_eq!(update_err, "Schedule not found.");
        probe_update.assert_not_notified();

        let probe_cancel = fx.arm_notify();
        let cancel_err = fx
            .call_err(
                &pm_a,
                BoardTool::ScheduleCancel,
                json!({ "schedule_id": foreign_id }),
            )
            .await?;
        assert_eq!(cancel_err, "Schedule not found.");
        probe_cancel.assert_not_notified();
    }
    fx.assert_no_bus_signal();
    Ok(())
}

#[tokio::test]
async fn schedule_tools_enforce_interval_cron_timezone_past_once_and_cap_guardrails()
-> Result<(), ScheduleMcpTestError> {
    let mut fx = ScheduleFixture::new("beamshift-mcp-sched-guard").await?;
    let pm_a = fx.manager_principal(fx.conv_a);

    let probe_short = fx.arm_notify();
    let short_err = fx
        .call_err(
            &pm_a,
            BoardTool::ScheduleCreate,
            json!({
                "prompt": "Too frequent",
                "trigger": { "kind": "interval", "every_secs": 30 }
            }),
        )
        .await?;
    assert!(short_err.contains("below minimum 60s"));
    probe_short.assert_not_notified();

    let probe_cron = fx.arm_notify();
    let bad_cron_err = fx
        .call_err(
            &pm_a,
            BoardTool::ScheduleCreate,
            json!({
                "prompt": "Bad cron",
                "trigger": { "kind": "cron", "expr": "* * * * * *" }
            }),
        )
        .await?;
    assert!(bad_cron_err.contains("invalid 5-field cron"));
    probe_cron.assert_not_notified();

    let probe_tz = fx.arm_notify();
    let bad_tz_err = fx
        .call_err(
            &pm_a,
            BoardTool::ScheduleCreate,
            json!({
                "prompt": "Bad tz",
                "trigger": { "kind": "cron", "expr": "0 * * * *", "timezone": "Mars/Olympus" }
            }),
        )
        .await?;
    assert!(bad_tz_err.contains("invalid IANA timezone"));
    probe_tz.assert_not_notified();

    let probe_past = fx.arm_notify();
    let past_err = fx
        .call_err(
            &pm_a,
            BoardTool::ScheduleCreate,
            json!({
                "prompt": "Past once",
                "trigger": { "kind": "once", "fire_at": now_millis()? - 10_000 }
            }),
        )
        .await?;
    assert!(past_err.contains("strictly after"));
    probe_past.assert_not_notified();

    let probe_foreign = fx.arm_notify();
    let foreign_field_err = fx
        .call_err(
            &pm_a,
            BoardTool::ScheduleCreate,
            json!({
                "prompt": "Sneaky",
                "conversation_id": fx.conv_b.as_i64(),
                "trigger": { "kind": "interval", "every_secs": 120 }
            }),
        )
        .await?;
    assert!(foreign_field_err.contains("Invalid tool arguments"));
    probe_foreign.assert_not_notified();

    for index in 0..MAX_ACTIVE_SCHEDULES_PER_CONVERSATION {
        let probe_slot = fx.arm_notify();
        let created: SchedulePayload = fx
            .call_ok(
                &pm_a,
                BoardTool::ScheduleCreate,
                json!({
                    "label": format!("Slot {index}"),
                    "prompt": format!("Check {index}"),
                    "trigger": { "kind": "interval", "every_secs": 120 }
                }),
            )
            .await?;
        assert!(created.id > 0);
        fx.assert_schedules_topic_published()?;
        probe_slot.assert_notified();
    }

    let probe_limit = fx.arm_notify();
    let limit_err = fx
        .call_err(
            &pm_a,
            BoardTool::ScheduleCreate,
            json!({
                "prompt": "Over cap",
                "trigger": { "kind": "interval", "every_secs": 120 }
            }),
        )
        .await?;
    assert!(limit_err.contains("limit reached"));
    probe_limit.assert_not_notified();
    fx.assert_no_bus_signal();
    Ok(())
}

#[tokio::test]
async fn schedule_tools_reject_subagent_subject() -> Result<(), ScheduleMcpTestError> {
    let fx = ScheduleFixture::new("beamshift-mcp-sched-subagent").await?;
    let subagent = McpPrincipal::for_role(
        String::from("jti-subagent"),
        McpSubject::Subagent(beamshift_core::subagent::SubagentId::new(9)),
        fx.project_id.clone(),
        McpRole::ProjectManager,
        String::from("Subagent"),
    );
    let visible_names: Vec<&str> = list_tools(&subagent)
        .into_iter()
        .map(|def| def.name)
        .collect();
    for tool in SCHEDULE_TOOLS {
        assert!(!tool.is_visible_to(&subagent));
        assert!(!visible_names.contains(&tool.as_str()));
        let err = fx.call_err(&subagent, tool, json!({})).await?;
        assert!(err.contains("Permission denied"));
    }
    let ctx = fx.ctx();
    let direct = handle_schedule_list(&ctx, &subagent, Some(json!({}))).await;
    assert!(matches!(
        direct,
        Err(ToolCallError::Schedule(
            ScheduleToolError::RequiresManagerSession
        ))
    ));
    Ok(())
}
