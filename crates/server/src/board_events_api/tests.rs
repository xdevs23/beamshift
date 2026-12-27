// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use axum::routing::get;
use beamshift_core::board::{BoardStore, NewTask, TaskId, TaskStatus, TaskTrack, TaskWriteGuard};
use beamshift_core::board_event::{BoardChangesPage, BoardChangesStatus};
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::ledger::ConversationId;
use beamshift_core::mcp_auth::{McpPermission, McpPrincipal, McpRole, McpSubject, McpTabScope};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::terminal::TabId;
use beamshift_guest_wire::{
    BoardChangesStatusWire, BoardNotificationBatch, MCP_BOARD_EVENTS_API_PATH, McpBridgeConfig,
};
use beamshift_ledger::bus::PushEnvelope;
use beamshift_store::{SqliteStore, StoreError};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::bus::ChangeHub;
use crate::guest_credentials::{GuestCredentials, GuestCredentialsError};
use crate::mcp_auth::{McpAuthError, McpTokenBroker, load_or_create_signing_key};

use super::{
    AttachedBus, BoardEventsState, ChangesQuery, PollConfig, PollError,
    authorize_board_events_principal, get_board_events, poll_debounced_board_events,
    poll_with_bus_receiver, query_board_changes_page,
};

#[derive(Debug)]
enum ApiTestError {
    Io(std::io::Error),
    Store(StoreError),
    Poll(PollError),
    Join(tokio::task::JoinError),
    Json(serde_json::Error),
    McpAuth(McpAuthError),
    Credentials(GuestCredentialsError),
    Http(&'static str),
}

impl std::fmt::Display for ApiTestError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => err.fmt(formatter),
            Self::Store(err) => err.fmt(formatter),
            Self::Poll(err) => err.fmt(formatter),
            Self::Join(err) => err.fmt(formatter),
            Self::Json(err) => err.fmt(formatter),
            Self::McpAuth(err) => err.fmt(formatter),
            Self::Credentials(err) => err.fmt(formatter),
            Self::Http(msg) => formatter.write_str(msg),
        }
    }
}

impl From<std::io::Error> for ApiTestError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<StoreError> for ApiTestError {
    fn from(value: StoreError) -> Self {
        Self::Store(value)
    }
}

impl From<PollError> for ApiTestError {
    fn from(value: PollError) -> Self {
        Self::Poll(value)
    }
}

impl From<tokio::task::JoinError> for ApiTestError {
    fn from(value: tokio::task::JoinError) -> Self {
        Self::Join(value)
    }
}

impl From<serde_json::Error> for ApiTestError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}

impl From<McpAuthError> for ApiTestError {
    fn from(value: McpAuthError) -> Self {
        Self::McpAuth(value)
    }
}

impl From<GuestCredentialsError> for ApiTestError {
    fn from(value: GuestCredentialsError) -> Self {
        Self::Credentials(value)
    }
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Result<Self, ApiTestError> {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.path) {
            tracing::warn!(path = %self.path.display(), %err, "cleanup temp dir");
        }
    }
}

fn setup_store(prefix: &str) -> Result<(TempDir, Arc<SqliteStore>, ProjectId), ApiTestError> {
    let dir = TempDir::new(prefix)?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let project_id = ProjectId::new("proj-push");
    let project = store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("Push Test"),
        root_path: dir.path.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(project.id, project_id);
    Ok((dir, store, project_id))
}

fn board_signal_envelope(seq: u64) -> PushEnvelope<ChangeSignal> {
    PushEnvelope {
        seq,
        ts_nanos: 0,
        event: ChangeSignal::new(ChangeTopic::Board),
    }
}

fn create_task_on_track(
    store: &SqliteStore,
    project_id: &ProjectId,
    title: &str,
    track: TaskTrack,
    guard: Option<&TaskWriteGuard>,
) -> Result<TaskId, ApiTestError> {
    let task = store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: title.to_owned(),
            description: String::new(),
            status: Some(TaskStatus::Ready),
            track: Some(track),
            task_type: None,
        },
        guard,
    )?;
    Ok(task.id)
}

fn manual_principal(project_id: &ProjectId, vm_id: &str) -> McpPrincipal {
    McpPrincipal::for_role(
        format!("jti-{vm_id}"),
        McpSubject::Vm(vm_id.to_owned()),
        project_id.clone(),
        McpRole::ManualSession,
        String::from("manual-agent"),
    )
}

#[tokio::test]
async fn bootstrap_poll_returns_latest_cursor_without_replaying() -> Result<(), ApiTestError> {
    let (dir, store, project_id) = setup_store("beamshift-board-events-bootstrap")?;
    assert!(dir.path.is_dir());
    let (hub, tabs_signal) = ChangeHub::new();
    drop(tabs_signal);
    let shutdown = CancellationToken::new();
    let manual = manual_principal(&project_id, "vm-boot");

    let bootstrap = poll_debounced_board_events(
        &store,
        &hub,
        &shutdown,
        &manual,
        PollConfig {
            after: None,
            wait: Duration::ZERO,
            debounce: Duration::ZERO,
            limit: 50,
        },
    )
    .await?;
    assert_eq!(bootstrap.status, BoardChangesStatusWire::Bootstrap);
    assert_eq!(bootstrap.next_cursor, 0);
    Ok(())
}

#[tokio::test]
async fn long_poll_carries_cursor_past_filtered_empty_and_coalesces_burst()
-> Result<(), ApiTestError> {
    let (dir, store, project_id) = setup_store("beamshift-board-events-debounce")?;
    assert!(dir.path.is_dir());
    let (hub, tabs_signal) = ChangeHub::new();
    drop(tabs_signal);
    let hub = Arc::new(hub);
    let shutdown = CancellationToken::new();
    let manual = manual_principal(&project_id, "vm-1");
    let pm_guard = McpPrincipal::for_role(
        String::from("jti-pm"),
        McpSubject::ManagerConversation(ConversationId::new(7)),
        project_id.clone(),
        McpRole::ProjectManager,
        String::from("Project Manager"),
    )
    .task_write_guard(false);

    let (tx, rx) = mpsc::channel(1);
    let (p_store, p_hub, p_shut, p_prin) = (
        Arc::clone(&store),
        Arc::clone(&hub),
        shutdown.clone(),
        manual.clone(),
    );
    let waiter = tokio::spawn(async move {
        let cfg = PollConfig {
            after: Some(0),
            wait: Duration::from_secs(30),
            debounce: Duration::from_millis(30),
            limit: 50,
        };
        poll_with_bus_receiver(
            &p_store,
            &p_hub,
            AttachedBus { rx, last_seq: None },
            &p_shut,
            &p_prin,
            0,
            cfg,
        )
        .await
    });

    let orch = create_task_on_track(
        &store,
        &project_id,
        "Orch only",
        TaskTrack::Orchestrated,
        Some(&pm_guard),
    )?;
    assert!(orch.as_i64() > 0);
    tx.send(board_signal_envelope(1))
        .await
        .map_err(|_| ApiTestError::Http("bus channel closed"))?;

    let p1 = tx
        .reserve()
        .await
        .map_err(|_| ApiTestError::Http("bus channel closed"))?;
    let t1 = create_task_on_track(
        &store,
        &project_id,
        "Burst task 1",
        TaskTrack::Manual,
        Some(&pm_guard),
    )?;
    assert!(t1.as_i64() > 0);
    p1.send(board_signal_envelope(2));

    let p2 = tx
        .reserve()
        .await
        .map_err(|_| ApiTestError::Http("bus channel closed"))?;
    let t2 = create_task_on_track(
        &store,
        &project_id,
        "Burst task 2",
        TaskTrack::Manual,
        Some(&pm_guard),
    )?;
    let t3 = create_task_on_track(
        &store,
        &project_id,
        "Burst task 3",
        TaskTrack::Manual,
        Some(&pm_guard),
    )?;
    assert!(t2.as_i64() > 0 && t3.as_i64() > 0);
    p2.send(board_signal_envelope(3));

    let batch = waiter.await??;
    assert_eq!(batch.status, BoardChangesStatusWire::ChangesAvailable);
    assert_eq!(batch.from_cursor, Some(1));
    assert_eq!(batch.events.len(), 3);
    assert_eq!(batch.next_cursor, batch.latest_cursor);
    assert!(batch.formatted_markdown.contains("3 changes"));
    assert!(batch.formatted_markdown.contains("Burst task 1"));
    assert!(batch.formatted_markdown.contains("Burst task 3"));
    Ok(())
}

#[test]
fn remaining_count_and_has_more_ignore_irrelevant_tail_events() -> Result<(), ApiTestError> {
    let (dir, store, project_id) = setup_store("beamshift-board-events-tail")?;
    assert!(dir.path.is_dir());
    let manual = McpPrincipal::for_role(
        String::from("jti-manual"),
        McpSubject::Vm(String::from("vm-manual")),
        project_id.clone(),
        McpRole::ManualSession,
        String::from("manual-agent"),
    );
    let manual_guard = manual.task_write_guard(false);

    let m1 = create_task_on_track(&store, &project_id, "Manual 1", TaskTrack::Manual, None)?;
    let m2 = create_task_on_track(&store, &project_id, "Manual 2", TaskTrack::Manual, None)?;
    let o1 = create_task_on_track(&store, &project_id, "Orch 1", TaskTrack::Orchestrated, None)?;
    let o2 = create_task_on_track(&store, &project_id, "Orch 2", TaskTrack::Orchestrated, None)?;
    let own = create_task_on_track(
        &store,
        &project_id,
        "Self manual",
        TaskTrack::Manual,
        Some(&manual_guard),
    )?;
    assert!(m1.as_i64() > 0 && m2.as_i64() > 0 && o1.as_i64() > 0 && o2.as_i64() > 0);
    assert!(own.as_i64() > 0);

    let page = query_board_changes_page(
        &store,
        &ChangesQuery {
            principal: &manual,
            after_cursor: Some(0),
            limit: 2,
            filter_task_id: None,
            exclude_self: true,
        },
    )?;
    assert_eq!(page.status, BoardChangesStatus::ChangesAvailable);
    assert_eq!(page.returned_count, 2);
    assert!(!page.has_more);
    assert_eq!(page.remaining_count, 0);
    assert_eq!(page.next_cursor, page.latest_cursor);
    assert_eq!(page.filtered_out_count, 3);

    let m3 = create_task_on_track(&store, &project_id, "Manual 3", TaskTrack::Manual, None)?;
    let o3 = create_task_on_track(&store, &project_id, "Orch 3", TaskTrack::Orchestrated, None)?;
    assert!(m3.as_i64() > 0 && o3.as_i64() > 0);

    let paged = query_board_changes_page(
        &store,
        &ChangesQuery {
            principal: &manual,
            after_cursor: Some(0),
            limit: 2,
            filter_task_id: None,
            exclude_self: true,
        },
    )?;
    assert!(paged.has_more);
    assert_eq!(paged.remaining_count, 1);
    assert_eq!(paged.next_cursor, paged.events[1].seq);

    Ok(())
}

struct SeededScopedTasks {
    manual_task: TaskId,
    orch_parent: TaskId,
    orch_sub: TaskId,
}

fn seed_scoped_tasks(
    store: &SqliteStore,
    project_id: &ProjectId,
    manual: &McpPrincipal,
) -> Result<SeededScopedTasks, ApiTestError> {
    let manual_task = store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Manual task"),
            description: String::new(),
            status: Some(TaskStatus::InProgress),
            track: Some(TaskTrack::Manual),
            task_type: None,
        },
        None,
    )?;
    let orch_parent = store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Orch parent"),
            description: String::new(),
            status: Some(TaskStatus::InProgress),
            track: Some(TaskTrack::Orchestrated),
            task_type: None,
        },
        None,
    )?;
    let orch_sub = store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            parent_task_id: Some(orch_parent.id),
            milestone_id: None,
            title: String::from("Orch subtask"),
            description: String::new(),
            status: None,
            track: None,
            task_type: None,
        },
        None,
    )?;
    let manual_guard = manual.task_write_guard(false);
    let own_manual = store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Self created"),
            description: String::new(),
            status: Some(TaskStatus::Recorded),
            track: Some(TaskTrack::Manual),
            task_type: None,
        },
        Some(&manual_guard),
    )?;
    assert!(own_manual.id.as_i64() > 0);
    Ok(SeededScopedTasks {
        manual_task: manual_task.id,
        orch_parent: orch_parent.id,
        orch_sub: orch_sub.id,
    })
}

#[tokio::test]
async fn push_endpoint_enforces_role_and_task_scoping() -> Result<(), ApiTestError> {
    let (dir, store, project_id) = setup_store("beamshift-board-events-scope")?;
    assert!(dir.path.is_dir());
    let (hub, tabs_signal) = ChangeHub::new();
    drop(tabs_signal);
    let shutdown = CancellationToken::new();

    let manual = McpPrincipal::for_role(
        String::from("jti-manual"),
        McpSubject::Vm(String::from("vm-1")),
        project_id.clone(),
        McpRole::ManualSession,
        String::from("manual-agent"),
    );
    let orch_unscoped = McpPrincipal::for_role(
        String::from("jti-orch-none"),
        McpSubject::Tab(TabId::new("tab-none")),
        project_id.clone(),
        McpRole::OrchestratedAgent,
        String::from("worker"),
    );
    let seeded = seed_scoped_tasks(&store, &project_id, &manual)?;

    let immediate = PollConfig {
        after: Some(0),
        wait: Duration::ZERO,
        debounce: Duration::ZERO,
        limit: 50,
    };
    let manual_batch =
        poll_debounced_board_events(&store, &hub, &shutdown, &manual, immediate).await?;
    assert_eq!(manual_batch.events.len(), 1);
    assert_eq!(
        manual_batch.events[0].task_id,
        Some(seeded.manual_task.as_i64())
    );

    let unscoped_batch =
        poll_debounced_board_events(&store, &hub, &shutdown, &orch_unscoped, immediate).await?;
    assert_eq!(unscoped_batch.status, BoardChangesStatusWire::FilteredEmpty);
    assert_eq!(
        unscoped_batch.events,
        [] as [beamshift_guest_wire::BoardNotificationEvent; 0]
    );

    let orch_scoped = McpPrincipal::for_role(
        String::from("jti-orch-scoped"),
        McpSubject::Tab(TabId::new("tab-scoped")),
        project_id,
        McpRole::OrchestratedAgent,
        String::from("worker"),
    )
    .with_scoped_task(seeded.orch_parent);
    let scoped_batch =
        poll_debounced_board_events(&store, &hub, &shutdown, &orch_scoped, immediate).await?;
    assert_eq!(scoped_batch.events.len(), 2);
    let task_ids: Vec<Option<i64>> = scoped_batch.events.iter().map(|e| e.task_id).collect();
    assert_eq!(
        task_ids,
        vec![
            Some(seeded.orch_parent.as_i64()),
            Some(seeded.orch_sub.as_i64())
        ]
    );

    Ok(())
}

async fn send_http_get(
    addr: std::net::SocketAddr,
    path_and_query: &str,
    bearer_token: Option<&str>,
) -> Result<(u16, String), ApiTestError> {
    let mut stream = TcpStream::connect(addr).await?;
    let auth_line = bearer_token.map_or_default(|tok| format!("Authorization: Bearer {tok}\r\n"));
    let request = format!(
        "GET {path_and_query} HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth_line}Connection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await?;
    let mut raw = Vec::new();
    let bytes_read = stream.read_to_end(&mut raw).await?;
    assert!(bytes_read > 0);
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or(ApiTestError::Http("malformed HTTP response"))?;
    let status_line = head
        .lines()
        .next()
        .ok_or(ApiTestError::Http("missing HTTP status line"))?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or(ApiTestError::Http("invalid HTTP status code"))?;
    Ok((status, body.to_owned()))
}

#[tokio::test]
async fn axum_handler_enforces_auth_forbidden_roles_query_clamping_and_filtered_pagination()
-> Result<(), ApiTestError> {
    let (dir, store, project_id) = setup_store("beamshift-board-events-http")?;
    let credentials = GuestCredentials::start(dir.path.join("creds")).await?;
    let signing_key = load_or_create_signing_key(&dir.path)?;
    let broker = Arc::new(McpTokenBroker::new(
        String::from("http://127.0.0.1/mcp"),
        signing_key,
        credentials.handle(),
    ));
    let (hub, tabs_signal) = ChangeHub::new();
    drop(tabs_signal);
    let shutdown = CancellationToken::new();

    let manual_file = broker
        .provision_tab(
            &TabId::new("tab-http-manual"),
            &project_id,
            McpTabScope::ManualSession,
            String::from("manual-agent"),
            None,
        )
        .await?;
    let manual_cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(&manual_file)?)?;

    let pm_file = broker
        .provision_manager_conversation(ConversationId::new(12), &project_id, None)
        .await?;
    let pm_cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(&pm_file)?)?;

    let t1 = create_task_on_track(
        &store,
        &project_id,
        "HTTP manual 1",
        TaskTrack::Manual,
        None,
    )?;
    let t2 = create_task_on_track(
        &store,
        &project_id,
        "HTTP orch 1",
        TaskTrack::Orchestrated,
        None,
    )?;
    assert!(t1.as_i64() > 0 && t2.as_i64() > 0);

    let state = BoardEventsState {
        store: Arc::clone(&store),
        bus: Arc::new(hub),
        mcp_auth: Arc::clone(&broker),
        shutdown: shutdown.clone(),
    };
    let app = Router::new()
        .route(MCP_BOARD_EVENTS_API_PATH, get(get_board_events))
        .with_state(state);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let server_shutdown = shutdown.clone();
    let server = tokio::spawn(async move {
        let serve_result = axum::serve(listener, app)
            .with_graceful_shutdown(async move { server_shutdown.cancelled().await })
            .await;
        assert!(serve_result.is_ok());
    });

    let (no_auth_status, _) = send_http_get(addr, MCP_BOARD_EVENTS_API_PATH, None).await?;
    assert_eq!(no_auth_status, StatusCode::UNAUTHORIZED.as_u16());

    let (bad_auth_status, _) =
        send_http_get(addr, MCP_BOARD_EVENTS_API_PATH, Some("not-a-jwt")).await?;
    assert_eq!(bad_auth_status, StatusCode::UNAUTHORIZED.as_u16());

    let (pm_status, _) =
        send_http_get(addr, MCP_BOARD_EVENTS_API_PATH, Some(&pm_cfg.token)).await?;
    assert_eq!(pm_status, StatusCode::FORBIDDEN.as_u16());

    let (ok_status, body) = send_http_get(
        addr,
        &format!("{MCP_BOARD_EVENTS_API_PATH}?after=0&wait_ms=0&debounce_ms=0&limit=0"),
        Some(&manual_cfg.token),
    )
    .await?;
    assert_eq!(ok_status, StatusCode::OK.as_u16());
    let batch: BoardNotificationBatch = serde_json::from_str(&body)?;
    assert_eq!(batch.status, BoardChangesStatusWire::ChangesAvailable);
    assert_eq!(batch.events.len(), 1);
    assert!(!batch.has_more);
    assert_eq!(batch.next_cursor, batch.latest_cursor);

    let mut no_read_principal = McpPrincipal::for_role(
        String::from("jti-no-read"),
        McpSubject::Vm(String::from("vm-no-read")),
        project_id,
        McpRole::ManualSession,
        String::from("manual-agent"),
    );
    let removed = no_read_principal
        .permissions
        .remove(&McpPermission::BoardTasksRead);
    assert!(removed);
    assert_eq!(
        authorize_board_events_principal(&no_read_principal),
        Err(StatusCode::FORBIDDEN)
    );

    shutdown.cancel();
    server.await?;
    credentials.shutdown().await;
    Ok(())
}

fn seed_v47_legacy_cursor_ceiling(store: &SqliteStore, ceiling: i64) -> Result<(), ApiTestError> {
    store.transact(move |tx| {
        assert_eq!(
            tx.execute(
                "INSERT INTO board_ledger_meta (key, int_value)
                 VALUES ('v47_legacy_cursor_ceiling', ?1);",
                [ceiling],
            )
            .map_err(|source| StoreError::Query {
                operation: "seed legacy cursor ceiling",
                source,
            })?,
            1
        );
        let _cleared: usize = tx
            .execute(
                "DELETE FROM sqlite_sequence WHERE name = 'board_entries';",
                [],
            )
            .map_err(|source| StoreError::Query {
                operation: "clear board_entries seq",
                source,
            })?;
        assert_eq!(
            tx.execute(
                "INSERT INTO sqlite_sequence (name, seq) VALUES ('board_entries', ?1);",
                [ceiling + 1],
            )
            .map_err(|source| StoreError::Query {
                operation: "seed board_entries seq",
                source,
            })?,
            1
        );
        Ok(())
    })?;
    Ok(())
}

fn query_for_principal(
    store: &SqliteStore,
    principal: &McpPrincipal,
    after_cursor: i64,
) -> Result<BoardChangesPage, StoreError> {
    query_board_changes_page(
        store,
        &ChangesQuery {
            principal,
            after_cursor: Some(after_cursor),
            limit: 50,
            filter_task_id: None,
            exclude_self: false,
        },
    )
}

#[test]
fn pre_v47_mcp_after_cursor_bootstraps_cleanly_without_replaying_baseline_or_skipping()
-> Result<(), ApiTestError> {
    let (dir, store, project_id) = setup_store("beamshift-board-events-v47-cursor")?;
    assert!(dir.path.is_dir());

    let empty_project = ProjectId::new("proj-empty-v47-cursor");
    drop(store.create_project(&NewProject {
        id: empty_project.clone(),
        name: String::from("Empty V47"),
        root_path: format!("/tmp/beamshift-test-empty-{}", Uuid::new_v4()),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?);
    seed_v47_legacy_cursor_ceiling(&store, 50)?;

    let baseline_task = create_task_on_track(
        &store,
        &project_id,
        "Migrated baseline",
        TaskTrack::Manual,
        None,
    )?;
    assert!(baseline_task.as_i64() > 0);
    let baseline_cursor = store.latest_board_event_cursor(&project_id)?;
    assert!(baseline_cursor > 50);

    let principal = McpPrincipal::for_role(
        String::from("jti-legacy-agent"),
        McpSubject::Vm(String::from("vm-legacy-agent")),
        project_id.clone(),
        McpRole::ManualSession,
        String::from("legacy-agent"),
    );

    let lower_cursor_page = query_for_principal(&store, &principal, 12)?;
    assert_eq!(lower_cursor_page.status, BoardChangesStatus::Bootstrap);
    assert_eq!(lower_cursor_page.from_cursor, Some(12));
    assert_eq!(lower_cursor_page.next_cursor, baseline_cursor);
    assert_eq!(lower_cursor_page.latest_cursor, baseline_cursor);
    assert_eq!(
        lower_cursor_page.events,
        [] as [beamshift_core::board_event::BoardEvent; 0]
    );

    let new_task = create_task_on_track(
        &store,
        &project_id,
        "Fresh post-v47",
        TaskTrack::Manual,
        None,
    )?;
    let next_page = query_for_principal(&store, &principal, lower_cursor_page.next_cursor)?;
    assert_eq!(next_page.status, BoardChangesStatus::ChangesAvailable);
    assert_eq!(next_page.events.len(), 1);
    assert_eq!(next_page.events[0].task_id, Some(new_task));

    let empty_principal = McpPrincipal::for_role(
        String::from("jti-empty-agent"),
        McpSubject::Vm(String::from("vm-empty-agent")),
        empty_project.clone(),
        McpRole::ManualSession,
        String::from("empty-agent"),
    );
    let higher_cursor_page = query_for_principal(&store, &empty_principal, 50)?;
    assert_eq!(higher_cursor_page.status, BoardChangesStatus::Bootstrap);
    assert_eq!(higher_cursor_page.next_cursor, 0);
    assert_eq!(
        higher_cursor_page.events,
        [] as [beamshift_core::board_event::BoardEvent; 0]
    );

    let empty_new_task = create_task_on_track(
        &store,
        &empty_project,
        "First after reset",
        TaskTrack::Manual,
        None,
    )?;
    let resumed_page =
        query_for_principal(&store, &empty_principal, higher_cursor_page.next_cursor)?;
    assert_eq!(resumed_page.status, BoardChangesStatus::ChangesAvailable);
    assert_eq!(resumed_page.events.len(), 1);
    assert_eq!(resumed_page.events[0].task_id, Some(empty_new_task));
    Ok(())
}
