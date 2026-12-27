// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::string::FromUtf8Error;
use std::sync::Arc;

use axum::http::StatusCode;
use axum::middleware;
use beamshift_contracts::{
    ApiErrorResponse, CreateScheduleActionRequest, CreateScheduleRequest,
    CreateScheduleTriggerRequest, DEFAULT_VM_TIMEZONE, HarnessId, InvalidHarnessId,
    MisfirePolicyWire, OverlapPolicyWire, PatchField, ReasoningEffortLevel, ScheduleActionWire,
    ScheduleDto, ScheduleListResponse, ScheduleOwnerWire, ScheduleStatusChangeWire,
    ScheduleStatusWire, ScheduleTriggerWire, UpdateScheduleRequest,
};
use beamshift_core::auth::{AuthStore, DEFAULT_TOKEN_TTL_SECS, SESSION_TTL_SECS};
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::ledger::{ConversationId, LedgerStore, ReasoningEffort};
use beamshift_core::manager_catalog::{CatalogModel, CatalogWriteGate, ManagerCatalogStore};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::schedule::MAX_ACTIVE_SCHEDULES_PER_CONVERSATION;
use beamshift_harness::HarnessLayerError;
use beamshift_ledger::bus::{AttachOutcome, PushEnvelope};
use beamshift_ledger::reactivity::{SCOPE, ScopeNotify};
use beamshift_store::{SqliteStore, StoreError};
use futures_util::FutureExt;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::futures::OwnedNotified;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{SchedulesApiState, routes};
use crate::auth::{BrowserAuthState, require_browser_auth};
use crate::bus::ChangeHub;
use crate::harness_policy::HarnessPolicy;
use crate::harness_policy::test_support::test_harness_policy;

#[derive(Debug)]
enum SchedulesApiTestError {
    Io(std::io::Error),
    Store(StoreError),
    Json(serde_json::Error),
    Utf8(FromUtf8Error),
    HarnessLayer(HarnessLayerError),
    InvalidHarness(InvalidHarnessId),
    Join(tokio::task::JoinError),
    Http(&'static str),
    MissingBusEvent(mpsc::error::TryRecvError),
    MissingSessionGrant,
}

impl fmt::Display for SchedulesApiTestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(formatter),
            Self::Store(err) => err.fmt(formatter),
            Self::Json(err) => err.fmt(formatter),
            Self::Utf8(err) => err.fmt(formatter),
            Self::HarnessLayer(err) => err.fmt(formatter),
            Self::InvalidHarness(err) => err.fmt(formatter),
            Self::Join(err) => err.fmt(formatter),
            Self::Http(message) => formatter.write_str(message),
            Self::MissingBusEvent(err) => write!(formatter, "missing schedules bus event: {err}"),
            Self::MissingSessionGrant => formatter.write_str("expected redeemed session grant"),
        }
    }
}

impl Error for SchedulesApiTestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Store(err) => Some(err),
            Self::Json(err) => Some(err),
            Self::Utf8(err) => Some(err),
            Self::HarnessLayer(err) => Some(err),
            Self::InvalidHarness(err) => Some(err),
            Self::Join(err) => Some(err),
            Self::MissingBusEvent(err) => Some(err),
            Self::Http(_) | Self::MissingSessionGrant => None,
        }
    }
}

impl From<std::io::Error> for SchedulesApiTestError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<StoreError> for SchedulesApiTestError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

impl From<serde_json::Error> for SchedulesApiTestError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err)
    }
}

impl From<FromUtf8Error> for SchedulesApiTestError {
    fn from(err: FromUtf8Error) -> Self {
        Self::Utf8(err)
    }
}

impl From<HarnessLayerError> for SchedulesApiTestError {
    fn from(err: HarnessLayerError) -> Self {
        Self::HarnessLayer(err)
    }
}

impl From<InvalidHarnessId> for SchedulesApiTestError {
    fn from(err: InvalidHarnessId) -> Self {
        Self::InvalidHarness(err)
    }
}

impl From<tokio::task::JoinError> for SchedulesApiTestError {
    fn from(err: tokio::task::JoinError) -> Self {
        Self::Join(err)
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
                "failed to remove schedules api test directory"
            );
        }
    }
}

struct NotifyProbe(Pin<Box<OwnedNotified>>);

impl NotifyProbe {
    fn assert_notified(mut self) {
        assert!(self.0.as_mut().now_or_never().is_some());
    }

    fn assert_not_notified(mut self) {
        assert!(self.0.as_mut().now_or_never().is_none());
    }
}

struct TestServer {
    dir: TempDirGuard,
    store: Arc<SqliteStore>,
    harnesses: Arc<HarnessPolicy>,
    project_id: ProjectId,
    primary_chat: ConversationId,
    secondary_chat: ConversationId,
    foreign_chat: ConversationId,
    addr: SocketAddr,
    bus_rx: mpsc::Receiver<PushEnvelope<ChangeSignal>>,
    tabs_scope: Arc<ScopeNotify>,
    schedule_notify: Arc<Notify>,
    shutdown: CancellationToken,
    handle: JoinHandle<()>,
}

impl TestServer {
    async fn start(prefix: &str) -> Result<Self, SchedulesApiTestError> {
        Self::start_with_auth(prefix, false).await
    }

    async fn start_with_auth(
        prefix: &str,
        enforce_auth: bool,
    ) -> Result<Self, SchedulesApiTestError> {
        let dir = TempDirGuard::new(prefix)?;
        let store = Arc::new(SqliteStore::open(&dir.path)?);
        let harnesses = test_harness_policy()?;

        let project_id = create_project(&store, "proj-a", &dir.path.join("a"))?;
        let other_project = create_project(&store, "proj-b", &dir.path.join("b"))?;
        let primary_chat = store.create_conversation(&project_id)?.id;
        let secondary_chat = store.create_conversation(&project_id)?.id;
        let foreign_chat = store.create_conversation(&other_project)?.id;

        let (bus, tabs_signal) = ChangeHub::new();
        let tabs_scope = Arc::new(ScopeNotify::new());
        SCOPE
            .scope(Arc::clone(&tabs_scope), async {
                tabs_signal.react();
            })
            .await;
        let bus = Arc::new(bus);
        let (bus_rx, attach_outcome) = bus.attach(None);
        assert_eq!(attach_outcome, AttachOutcome::Replayed { count: 0 });
        let schedule_notify = Arc::new(Notify::new());
        let shutdown = CancellationToken::new();

        let state = SchedulesApiState {
            store: Arc::clone(&store),
            harnesses: Arc::clone(&harnesses),
            bus: Arc::clone(&bus),
            schedule_notify: Arc::clone(&schedule_notify),
        };
        let app = if enforce_auth {
            let auth_state = BrowserAuthState {
                store: Arc::clone(&store),
            };
            routes()
                .layer(middleware::from_fn_with_state(
                    auth_state,
                    require_browser_auth,
                ))
                .with_state(state)
        } else {
            let owner = crate::auth_test_support::owner_session(&store)?;
            routes().layer(axum::Extension(owner)).with_state(state)
        };
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server_shutdown = shutdown.clone();
        let handle = tokio::spawn(async move {
            let result = axum::serve(listener, app)
                .with_graceful_shutdown(async move { server_shutdown.cancelled().await })
                .await;
            assert!(result.is_ok());
        });

        Ok(Self {
            dir,
            store,
            harnesses,
            project_id,
            primary_chat,
            secondary_chat,
            foreign_chat,
            addr,
            bus_rx,
            tabs_scope,
            schedule_notify,
            shutdown,
            handle,
        })
    }

    fn seed_pi_models(&self) -> Result<(), SchedulesApiTestError> {
        let pi = HarnessId::parse("pi")?;
        assert!(self.harnesses.is_harness_allowed(&self.store, &pi)?);
        let written = self.store.replace_harness_models_if_allowed(
            &pi,
            CatalogWriteGate::Unconditional,
            &[CatalogModel {
                harness: pi.clone(),
                id: String::from("pi-pro"),
                name: String::from("Pi Pro"),
                provider: None,
                context: None,
                default_effort: ReasoningEffort::Medium,
                supported_efforts: vec![ReasoningEffort::Low, ReasoningEffort::Medium],
            }],
        )?;
        assert!(written);
        Ok(())
    }

    fn arm_notify(&self) -> NotifyProbe {
        let mut notified = Box::pin(Arc::clone(&self.schedule_notify).notified_owned());
        if notified.as_mut().enable() {
            let mut fresh = Box::pin(Arc::clone(&self.schedule_notify).notified_owned());
            assert!(!fresh.as_mut().enable());
            return NotifyProbe(fresh);
        }
        NotifyProbe(notified)
    }

    fn drain_bus(&mut self) {
        while self.bus_rx.try_recv().is_ok() {}
    }

    fn expect_schedule_bus_event(&mut self) -> Result<(), SchedulesApiTestError> {
        let envelope = self
            .bus_rx
            .try_recv()
            .map_err(SchedulesApiTestError::MissingBusEvent)?;
        assert_eq!(envelope.event.topic, ChangeTopic::Schedules);
        Ok(())
    }

    fn assert_no_bus_event(&mut self) {
        assert!(self.bus_rx.try_recv().is_err());
    }

    async fn send(
        &self,
        method: &str,
        path: &str,
        body: Option<&str>,
    ) -> Result<(u16, String), SchedulesApiTestError> {
        send_http(self.addr, method, path, body, None).await
    }

    async fn send_with_cookie(
        &self,
        method: &str,
        path: &str,
        body: Option<&str>,
        cookie: &str,
    ) -> Result<(u16, String), SchedulesApiTestError> {
        send_http(self.addr, method, path, body, Some(cookie)).await
    }

    async fn send_json<B: Serialize, R: DeserializeOwned>(
        &self,
        method: &str,
        path: &str,
        payload: &B,
    ) -> Result<(u16, R), SchedulesApiTestError> {
        let encoded = serde_json::to_string(payload)?;
        let (status, body) = self.send(method, path, Some(&encoded)).await?;
        let parsed = serde_json::from_str(&body)?;
        Ok((status, parsed))
    }

    async fn create_schedule(
        &self,
        req: &CreateScheduleRequest,
    ) -> Result<(u16, ScheduleDto), SchedulesApiTestError> {
        let path = format!("/api/projects/{}/schedules", self.project_id);
        self.send_json("POST", &path, req).await
    }

    async fn create_schedule_err(
        &self,
        req: &CreateScheduleRequest,
    ) -> Result<(u16, ApiErrorResponse), SchedulesApiTestError> {
        let path = format!("/api/projects/{}/schedules", self.project_id);
        self.send_json("POST", &path, req).await
    }

    async fn get_list(
        &self,
        suffix: &str,
    ) -> Result<(u16, ScheduleListResponse), SchedulesApiTestError> {
        let path = format!("/api/projects/{}/schedules{suffix}", self.project_id);
        let (status, body) = self.send("GET", &path, None).await?;
        Ok((status, serde_json::from_str(&body)?))
    }

    async fn stop(self) -> Result<(), SchedulesApiTestError> {
        assert!(self.tabs_scope.changed().now_or_never().is_none());
        assert!(self.dir.path.exists());
        self.shutdown.cancel();
        self.handle.await?;
        Ok(())
    }
}

fn create_project(
    store: &SqliteStore,
    id: &str,
    root: &std::path::Path,
) -> Result<ProjectId, StoreError> {
    let project_id = ProjectId::new(id);
    let created = store.create_project(&NewProject {
        id: project_id.clone(),
        name: format!("Project {id}"),
        root_path: root.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(created.id, project_id);
    Ok(project_id)
}

async fn send_http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    body: Option<&str>,
    cookie: Option<&str>,
) -> Result<(u16, String), SchedulesApiTestError> {
    let mut stream = TcpStream::connect(addr).await?;
    let payload = body.unwrap_or("");
    let cookie_header = cookie.map_or_else(String::new, |val| format!("Cookie: {val}\r\n"));
    let request = if body.is_some() {
        format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{cookie_header}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        )
    } else {
        format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{cookie_header}Connection: close\r\n\r\n"
        )
    };
    stream.write_all(request.as_bytes()).await?;

    let mut raw = Vec::new();
    let bytes_read = stream.read_to_end(&mut raw).await?;
    assert!(bytes_read > 0);
    let text = String::from_utf8(raw)?;
    let (head, resp_body) = text
        .split_once("\r\n\r\n")
        .ok_or(SchedulesApiTestError::Http("malformed HTTP response"))?;
    let status_line = head
        .lines()
        .next()
        .ok_or(SchedulesApiTestError::Http("missing status line"))?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or(SchedulesApiTestError::Http("invalid status code"))?;
    Ok((status, resp_body.to_owned()))
}

fn wake_request(
    conversation_id: ConversationId,
    label: Option<&str>,
    prompt: &str,
    trigger: CreateScheduleTriggerRequest,
) -> CreateScheduleRequest {
    CreateScheduleRequest {
        label: label.map(str::to_owned),
        trigger,
        action: CreateScheduleActionRequest::WakeManagerConversation {
            conversation_id: conversation_id.as_i64(),
            prompt: prompt.to_owned(),
        },
        misfire_policy: None,
        overlap_policy: None,
        max_fires: None,
    }
}

#[tokio::test]
async fn list_schedules_filters_by_project_conversation_and_status()
-> Result<(), SchedulesApiTestError> {
    let mut server = TestServer::start("beamshift-sched-api-list").await?;
    server.seed_pi_models()?;

    let (status, first) = server
        .create_schedule(&wake_request(
            server.primary_chat,
            Some("Chat A1"),
            "Ping A1",
            CreateScheduleTriggerRequest::Interval { every_secs: 60 },
        ))
        .await?;
    assert_eq!(status, StatusCode::CREATED.as_u16());

    let (status, second) = server
        .create_schedule(&CreateScheduleRequest {
            label: Some(String::from("Chat A2")),
            trigger: CreateScheduleTriggerRequest::Cron {
                expr: String::from("0 9 * * *"),
                timezone: None,
            },
            action: CreateScheduleActionRequest::WakeManagerConversation {
                conversation_id: server.secondary_chat.as_i64(),
                prompt: String::from("Ping A2"),
            },
            misfire_policy: Some(MisfirePolicyWire::Skip),
            overlap_policy: Some(OverlapPolicyWire::Queue),
            max_fires: Some(4),
        })
        .await?;
    assert_eq!(status, StatusCode::CREATED.as_u16());
    assert_eq!(
        second.trigger,
        ScheduleTriggerWire::Cron {
            expr: String::from("0 9 * * *"),
            timezone: String::from(DEFAULT_VM_TIMEZONE),
        }
    );

    let (status, project_sched) = server
        .create_schedule(&CreateScheduleRequest {
            label: Some(String::from("Project A")),
            trigger: CreateScheduleTriggerRequest::Interval { every_secs: 180 },
            action: CreateScheduleActionRequest::StartManagerConversation {
                prompt: String::from("Daily check"),
                harness: None,
                model: None,
                reasoning_effort: None,
            },
            misfire_policy: None,
            overlap_policy: None,
            max_fires: None,
        })
        .await?;
    assert_eq!(status, StatusCode::CREATED.as_u16());
    assert_eq!(
        project_sched.owner,
        ScheduleOwnerWire::Project {
            project_id: server.project_id.as_str().to_owned(),
        }
    );

    let (status, paused_dto): (u16, ScheduleDto) = server
        .send_json(
            "PATCH",
            &format!("/api/schedules/{}", second.id),
            &UpdateScheduleRequest {
                status: Some(ScheduleStatusChangeWire::Pause),
                ..UpdateScheduleRequest::default()
            },
        )
        .await?;
    assert_eq!(status, StatusCode::OK.as_u16());
    assert_eq!(paused_dto.status, ScheduleStatusWire::Paused);

    let (status, all) = server.get_list("").await?;
    assert_eq!(status, StatusCode::OK.as_u16());
    assert_eq!(all.schedules.len(), 3);

    let (status, by_chat) = server
        .get_list(&format!(
            "?conversation_id={}",
            server.primary_chat.as_i64()
        ))
        .await?;
    assert_eq!(status, StatusCode::OK.as_u16());
    assert_eq!(by_chat.schedules.len(), 1);
    assert_eq!(by_chat.schedules[0].id, first.id);

    let (status, paused) = server.get_list("?status=paused").await?;
    assert_eq!(status, StatusCode::OK.as_u16());
    assert_eq!(paused.schedules.len(), 1);
    assert_eq!(paused.schedules[0].id, second.id);

    server.drain_bus();
    server.stop().await
}

#[tokio::test]
async fn list_schedules_rejects_invalid_status_foreign_chat_and_missing_project()
-> Result<(), SchedulesApiTestError> {
    let server = TestServer::start("beamshift-sched-api-list-err").await?;

    let (status, body) = server
        .send(
            "GET",
            &format!("/api/projects/{}/schedules?status=bogus", server.project_id),
            None,
        )
        .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST.as_u16());
    let err: ApiErrorResponse = serde_json::from_str(&body)?;
    assert_eq!(err.code, "invalid_status");

    let (status, body) = server
        .send(
            "GET",
            &format!(
                "/api/projects/{}/schedules?conversation_id={}",
                server.project_id,
                server.foreign_chat.as_i64()
            ),
            None,
        )
        .await?;
    assert_eq!(status, StatusCode::NOT_FOUND.as_u16());
    let err: ApiErrorResponse = serde_json::from_str(&body)?;
    assert_eq!(err.code, "conversation_not_found");

    let (status, body) = server
        .send("GET", "/api/projects/no-such-project/schedules", None)
        .await?;
    assert_eq!(status, StatusCode::NOT_FOUND.as_u16());
    let err: ApiErrorResponse = serde_json::from_str(&body)?;
    assert_eq!(err.code, "project_not_found");

    server.stop().await
}

#[tokio::test]
async fn create_schedule_validates_start_conversation_consent_catalog_and_pins_harness()
-> Result<(), SchedulesApiTestError> {
    let mut server = TestServer::start("beamshift-sched-api-consent").await?;
    let cc = HarnessId::parse("cc")?;
    let pi = HarnessId::parse("pi")?;

    let probe = server.arm_notify();
    let (status, err) = server
        .create_schedule_err(&CreateScheduleRequest {
            label: None,
            trigger: CreateScheduleTriggerRequest::Interval { every_secs: 60 },
            action: CreateScheduleActionRequest::StartManagerConversation {
                prompt: String::from("Run review"),
                harness: Some(cc),
                model: None,
                reasoning_effort: None,
            },
            misfire_policy: None,
            overlap_policy: None,
            max_fires: None,
        })
        .await?;
    assert_eq!(status, StatusCode::FORBIDDEN.as_u16());
    assert_eq!(err.code, "harness_consent_required");
    probe.assert_not_notified();
    server.assert_no_bus_event();

    let probe = server.arm_notify();
    let (status, err) = server
        .create_schedule_err(&CreateScheduleRequest {
            label: None,
            trigger: CreateScheduleTriggerRequest::Interval { every_secs: 60 },
            action: CreateScheduleActionRequest::StartManagerConversation {
                prompt: String::from("Run review"),
                harness: None,
                model: None,
                reasoning_effort: None,
            },
            misfire_policy: None,
            overlap_policy: None,
            max_fires: None,
        })
        .await?;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE.as_u16());
    assert_eq!(err.code, "catalog_unavailable");
    probe.assert_not_notified();
    server.assert_no_bus_event();

    server.seed_pi_models()?;

    let probe = server.arm_notify();
    let (status, pinned) = server
        .create_schedule(&CreateScheduleRequest {
            label: Some(String::from("Model pinned")),
            trigger: CreateScheduleTriggerRequest::Interval { every_secs: 120 },
            action: CreateScheduleActionRequest::StartManagerConversation {
                prompt: String::from("Check build"),
                harness: None,
                model: Some(String::from("pi-pro")),
                reasoning_effort: Some(ReasoningEffortLevel::Low),
            },
            misfire_policy: None,
            overlap_policy: None,
            max_fires: None,
        })
        .await?;
    assert_eq!(status, StatusCode::CREATED.as_u16());
    probe.assert_notified();
    server.expect_schedule_bus_event()?;
    assert_eq!(
        pinned.action,
        ScheduleActionWire::StartManagerConversation {
            project_id: server.project_id.as_str().to_owned(),
            prompt: String::from("Check build"),
            harness: Some(pi),
            model: Some(String::from("pi-pro")),
            reasoning_effort: Some(ReasoningEffortLevel::Low),
        }
    );

    server.stop().await
}

#[tokio::test]
async fn create_schedule_rejects_invalid_inputs_and_unknown_variants()
-> Result<(), SchedulesApiTestError> {
    let mut server = TestServer::start("beamshift-sched-api-invalid").await?;
    let post_path = format!("/api/projects/{}/schedules", server.project_id);

    let probe = server.arm_notify();
    let (status, err) = server
        .create_schedule_err(&wake_request(
            server.primary_chat,
            None,
            "Too fast",
            CreateScheduleTriggerRequest::Interval { every_secs: 10 },
        ))
        .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST.as_u16());
    assert_eq!(err.code, "invalid_schedule");
    probe.assert_not_notified();
    server.assert_no_bus_event();

    let probe = server.arm_notify();
    let (status, err) = server
        .create_schedule_err(&wake_request(
            server.primary_chat,
            None,
            "   ",
            CreateScheduleTriggerRequest::Interval { every_secs: 60 },
        ))
        .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST.as_u16());
    assert_eq!(err.code, "invalid_schedule");
    probe.assert_not_notified();
    server.assert_no_bus_event();

    for (raw_payload, expected_code) in [
        (
            json!({
                "trigger": { "kind": "rrule", "expr": "FREQ=DAILY" },
                "action": {
                    "kind": "wake_manager_conversation",
                    "conversation_id": server.primary_chat.as_i64(),
                    "prompt": "Check",
                },
            })
            .to_string(),
            "invalid_trigger_kind",
        ),
        (
            json!({
                "trigger": { "kind": "interval", "every_secs": 60 },
                "action": { "kind": "run_command", "cmd": "ls" },
            })
            .to_string(),
            "invalid_action_kind",
        ),
        (
            json!({
                "trigger": { "kind": "interval", "every_secs": 60 },
                "action": {
                    "kind": "wake_manager_conversation",
                    "conversation_id": server.primary_chat.as_i64(),
                    "prompt": "Check",
                },
                "misfire_policy": "catch_up",
            })
            .to_string(),
            "invalid_misfire_policy",
        ),
        (
            json!({
                "trigger": { "kind": "interval", "every_secs": 60 },
                "action": {
                    "kind": "wake_manager_conversation",
                    "conversation_id": server.primary_chat.as_i64(),
                    "prompt": "Check",
                },
                "overlap_policy": "cancel",
            })
            .to_string(),
            "invalid_overlap_policy",
        ),
    ] {
        let probe = server.arm_notify();
        let (status, body) = server.send("POST", &post_path, Some(&raw_payload)).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST.as_u16());
        let err: ApiErrorResponse = serde_json::from_str(&body)?;
        assert_eq!(err.code, expected_code);
        probe.assert_not_notified();
        server.assert_no_bus_event();
    }

    server.stop().await
}

#[tokio::test]
async fn create_schedule_rejects_foreign_chat_and_active_limit() -> Result<(), SchedulesApiTestError>
{
    let mut server = TestServer::start("beamshift-sched-api-limits").await?;

    let probe = server.arm_notify();
    let (status, err) = server
        .create_schedule_err(&wake_request(
            server.foreign_chat,
            None,
            "Wrong project",
            CreateScheduleTriggerRequest::Interval { every_secs: 60 },
        ))
        .await?;
    assert_eq!(status, StatusCode::NOT_FOUND.as_u16());
    assert_eq!(err.code, "conversation_not_found");
    probe.assert_not_notified();
    server.assert_no_bus_event();

    let valid_wake = wake_request(
        server.primary_chat,
        None,
        "Cap test",
        CreateScheduleTriggerRequest::Interval { every_secs: 60 },
    );
    for _ in 0..MAX_ACTIVE_SCHEDULES_PER_CONVERSATION {
        let (status, created) = server.create_schedule(&valid_wake).await?;
        assert_eq!(status, StatusCode::CREATED.as_u16());
        assert_eq!(created.status, ScheduleStatusWire::Active);
    }
    server.drain_bus();

    let probe = server.arm_notify();
    let (status, err) = server.create_schedule_err(&valid_wake).await?;
    assert_eq!(status, StatusCode::CONFLICT.as_u16());
    assert_eq!(err.code, "active_schedule_limit_reached");
    probe.assert_not_notified();
    server.assert_no_bus_event();

    server.stop().await
}

#[tokio::test]
async fn get_and_patch_reject_empty_unknown_missing_blank_and_skip_noop_notifications()
-> Result<(), SchedulesApiTestError> {
    let mut server = TestServer::start("beamshift-sched-api-noop").await?;

    let (status, wake) = server
        .create_schedule(&wake_request(
            server.primary_chat,
            Some("Initial"),
            "Original wake",
            CreateScheduleTriggerRequest::Interval { every_secs: 60 },
        ))
        .await?;
    assert_eq!(status, StatusCode::CREATED.as_u16());
    server.expect_schedule_bus_event()?;

    let (status, body) = server
        .send("GET", &format!("/api/schedules/{}", wake.id), None)
        .await?;
    assert_eq!(status, StatusCode::OK.as_u16());
    let fetched: ScheduleDto = serde_json::from_str(&body)?;
    assert_eq!(fetched.id, wake.id);

    let (status, body) = server.send("GET", "/api/schedules/999999", None).await?;
    assert_eq!(status, StatusCode::NOT_FOUND.as_u16());
    let err: ApiErrorResponse = serde_json::from_str(&body)?;
    assert_eq!(err.code, "schedule_not_found");

    let probe = server.arm_notify();
    let (status, body) = server
        .send(
            "PATCH",
            "/api/schedules/999999",
            Some(r#"{"status":"pause"}"#),
        )
        .await?;
    assert_eq!(status, StatusCode::NOT_FOUND.as_u16());
    let err: ApiErrorResponse = serde_json::from_str(&body)?;
    assert_eq!(err.code, "schedule_not_found");
    probe.assert_not_notified();
    server.assert_no_bus_event();

    let patch_path = format!("/api/schedules/{}", wake.id);
    for (raw, expected_code) in [
        (String::from("{}"), "empty_patch"),
        (
            json!({ "status": "snooze" }).to_string(),
            "invalid_status_change",
        ),
        (
            json!({ "misfire_policy": "catch_up" }).to_string(),
            "invalid_misfire_policy",
        ),
        (
            json!({ "overlap_policy": "cancel" }).to_string(),
            "invalid_overlap_policy",
        ),
        (
            json!({ "trigger": { "kind": "rrule" } }).to_string(),
            "invalid_trigger_kind",
        ),
        (json!({ "prompt": "   " }).to_string(), "invalid_schedule"),
    ] {
        let probe = server.arm_notify();
        let (status, body) = server.send("PATCH", &patch_path, Some(&raw)).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST.as_u16());
        let err: ApiErrorResponse = serde_json::from_str(&body)?;
        assert_eq!(err.code, expected_code);
        probe.assert_not_notified();
        server.assert_no_bus_event();
    }

    let pause_req = UpdateScheduleRequest {
        status: Some(ScheduleStatusChangeWire::Pause),
        ..UpdateScheduleRequest::default()
    };
    let probe = server.arm_notify();
    let (status, paused): (u16, ScheduleDto) =
        server.send_json("PATCH", &patch_path, &pause_req).await?;
    assert_eq!(status, StatusCode::OK.as_u16());
    assert_eq!(paused.status, ScheduleStatusWire::Paused);
    assert_eq!(paused.next_fire_at, None);
    probe.assert_notified();
    server.expect_schedule_bus_event()?;

    let probe = server.arm_notify();
    let (status, noop): (u16, ScheduleDto) =
        server.send_json("PATCH", &patch_path, &pause_req).await?;
    assert_eq!(status, StatusCode::OK.as_u16());
    assert_eq!(noop.status, ScheduleStatusWire::Paused);
    probe.assert_not_notified();
    server.assert_no_bus_event();

    server.stop().await
}

#[tokio::test]
async fn patch_updates_prompt_on_both_action_variants() -> Result<(), SchedulesApiTestError> {
    let mut server = TestServer::start("beamshift-sched-api-edit").await?;
    server.seed_pi_models()?;
    let pi = HarnessId::parse("pi")?;

    let (status, wake) = server
        .create_schedule(&CreateScheduleRequest {
            label: Some(String::from("Initial")),
            trigger: CreateScheduleTriggerRequest::Interval { every_secs: 60 },
            action: CreateScheduleActionRequest::WakeManagerConversation {
                conversation_id: server.primary_chat.as_i64(),
                prompt: String::from("Original wake"),
            },
            misfire_policy: None,
            overlap_policy: None,
            max_fires: Some(5),
        })
        .await?;
    assert_eq!(status, StatusCode::CREATED.as_u16());
    server.expect_schedule_bus_event()?;

    let (status, start) = server
        .create_schedule(&CreateScheduleRequest {
            label: None,
            trigger: CreateScheduleTriggerRequest::Interval { every_secs: 90 },
            action: CreateScheduleActionRequest::StartManagerConversation {
                prompt: String::from("Original start"),
                harness: Some(pi.clone()),
                model: Some(String::from("pi-pro")),
                reasoning_effort: Some(ReasoningEffortLevel::Medium),
            },
            misfire_policy: None,
            overlap_policy: None,
            max_fires: None,
        })
        .await?;
    assert_eq!(status, StatusCode::CREATED.as_u16());
    server.expect_schedule_bus_event()?;

    let probe = server.arm_notify();
    let (status, resumed): (u16, ScheduleDto) = server
        .send_json(
            "PATCH",
            &format!("/api/schedules/{}", wake.id),
            &UpdateScheduleRequest {
                label: PatchField::Clear,
                prompt: Some(String::from("Updated wake prompt")),
                max_fires: PatchField::Clear,
                status: Some(ScheduleStatusChangeWire::Resume),
                ..UpdateScheduleRequest::default()
            },
        )
        .await?;
    assert_eq!(status, StatusCode::OK.as_u16());
    assert_eq!(resumed.status, ScheduleStatusWire::Active);
    assert!(resumed.next_fire_at.is_some());
    assert_eq!(resumed.label, None);
    assert_eq!(resumed.max_fires, None);
    assert_eq!(
        resumed.action,
        ScheduleActionWire::WakeManagerConversation {
            conversation_id: server.primary_chat.as_i64(),
            prompt: String::from("Updated wake prompt"),
        }
    );
    probe.assert_notified();
    server.expect_schedule_bus_event()?;

    let (status, updated_start): (u16, ScheduleDto) = server
        .send_json(
            "PATCH",
            &format!("/api/schedules/{}", start.id),
            &UpdateScheduleRequest {
                label: PatchField::Set(String::from("Renamed")),
                prompt: Some(String::from("Updated start prompt")),
                ..UpdateScheduleRequest::default()
            },
        )
        .await?;
    assert_eq!(status, StatusCode::OK.as_u16());
    assert_eq!(updated_start.label.as_deref(), Some("Renamed"));
    assert_eq!(
        updated_start.action,
        ScheduleActionWire::StartManagerConversation {
            project_id: server.project_id.as_str().to_owned(),
            prompt: String::from("Updated start prompt"),
            harness: Some(pi),
            model: Some(String::from("pi-pro")),
            reasoning_effort: Some(ReasoningEffortLevel::Medium),
        }
    );
    server.expect_schedule_bus_event()?;

    server.stop().await
}

#[tokio::test]
async fn delete_schedule_notifies_once_and_second_delete_is_not_found()
-> Result<(), SchedulesApiTestError> {
    let mut server = TestServer::start("beamshift-sched-api-del").await?;

    let (status, wake) = server
        .create_schedule(&wake_request(
            server.primary_chat,
            Some("Delete me"),
            "Check",
            CreateScheduleTriggerRequest::Interval { every_secs: 60 },
        ))
        .await?;
    assert_eq!(status, StatusCode::CREATED.as_u16());
    server.expect_schedule_bus_event()?;

    let probe = server.arm_notify();
    let (status, body) = server
        .send("DELETE", &format!("/api/schedules/{}", wake.id), None)
        .await?;
    assert_eq!(status, StatusCode::NO_CONTENT.as_u16());
    assert_eq!(body, "");
    probe.assert_notified();
    server.expect_schedule_bus_event()?;

    let probe = server.arm_notify();
    let (status, body) = server
        .send("DELETE", &format!("/api/schedules/{}", wake.id), None)
        .await?;
    assert_eq!(status, StatusCode::NOT_FOUND.as_u16());
    let err: ApiErrorResponse = serde_json::from_str(&body)?;
    assert_eq!(err.code, "schedule_not_found");
    probe.assert_not_notified();
    server.assert_no_bus_event();

    server.stop().await
}

#[tokio::test]
async fn browser_auth_middleware_rejects_unauthenticated_requests_and_allows_valid_session()
-> Result<(), SchedulesApiTestError> {
    let mut server = TestServer::start_with_auth("beamshift-sched-api-auth", true).await?;
    let list_path = format!("/api/projects/{}/schedules", server.project_id);

    let (status, body) = server.send("GET", &list_path, None).await?;
    assert_eq!(status, StatusCode::UNAUTHORIZED.as_u16());
    let err: ApiErrorResponse = serde_json::from_str(&body)?;
    assert_eq!(err.code, "unauthorized");

    let probe = server.arm_notify();
    let create_body = serde_json::to_string(&wake_request(
        server.primary_chat,
        Some("Blocked"),
        "Must fail auth",
        CreateScheduleTriggerRequest::Interval { every_secs: 60 },
    ))?;
    let (status, body) = server.send("POST", &list_path, Some(&create_body)).await?;
    assert_eq!(status, StatusCode::UNAUTHORIZED.as_u16());
    let err: ApiErrorResponse = serde_json::from_str(&body)?;
    assert_eq!(err.code, "unauthorized");
    probe.assert_not_notified();
    server.assert_no_bus_event();

    let token_grant = server.store.create_auth_token(DEFAULT_TOKEN_TTL_SECS)?;
    let session_grant = server
        .store
        .redeem_auth_token(&token_grant.token, SESSION_TTL_SECS)?
        .ok_or(SchedulesApiTestError::MissingSessionGrant)?;
    let cookie = format!(
        "beamshift_session={}",
        session_grant.session.expose_secret()
    );

    let (status, body) = server
        .send_with_cookie("GET", &list_path, None, &cookie)
        .await?;
    assert_eq!(status, StatusCode::OK.as_u16());
    let listed: ScheduleListResponse = serde_json::from_str(&body)?;
    assert_eq!(
        listed.schedules,
        [] as [beamshift_contracts::ScheduleDto; 0]
    );

    server.stop().await
}

#[tokio::test]
async fn create_wake_schedule_rejects_conversation_with_disabled_model()
-> Result<(), SchedulesApiTestError> {
    use beamshift_core::ledger::{BlockPayload, NewBlock};
    use beamshift_core::model_curation::{DiscoveredModelOverrideSpec, ModelCurationStore};

    let server = TestServer::start("beamshift-sched-api-curation").await?;
    let pi = HarnessId::parse("pi")?;
    let seeded = server.store.replace_harness_models_if_allowed(
        &pi,
        CatalogWriteGate::Unconditional,
        &[CatalogModel {
            harness: pi.clone(),
            id: String::from("pi-fast"),
            name: String::from("Pi Fast"),
            provider: None,
            context: None,
            default_effort: ReasoningEffort::Medium,
            supported_efforts: vec![ReasoningEffort::Medium],
        }],
    )?;
    assert!(seeded);
    let appended = server.store.append_blocks(
        server.primary_chat,
        &[NewBlock::hidden(BlockPayload::ConversationConfig {
            harness: pi.as_str().to_owned(),
            model: String::from("pi-fast"),
            reasoning_effort: ReasoningEffort::Medium,
        })],
    )?;
    assert_eq!(appended.len(), 1);

    let disabled = server
        .store
        .upsert_discovered_model_override(&DiscoveredModelOverrideSpec {
            harness: pi.clone(),
            model_id: String::from("pi-fast"),
            enabled: Some(false),
            display_name: None,
        })?;
    assert!(disabled.is_explicitly_disabled(&pi, "pi-fast"));

    let (status, err): (u16, ApiErrorResponse) = server
        .send_json(
            "POST",
            &format!("/api/projects/{}/schedules", server.project_id),
            &wake_request(
                server.primary_chat,
                Some("Disabled model wake"),
                "Check",
                CreateScheduleTriggerRequest::Interval { every_secs: 60 },
            ),
        )
        .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST.as_u16());
    assert_eq!(err.code, "model_not_allowed");

    server.stop().await
}
