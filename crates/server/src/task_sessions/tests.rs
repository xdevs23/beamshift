// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::error::Error;
use std::fs;
use std::net::SocketAddr;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use beamshift_contracts::{
    BoardSnapshot, ClaimLivenessWire, CreateManagerConversationRequest,
    ForkManagerContinuationKind, ForkManagerContinuationRequest, OpenTabRequest,
    ProjectBranchesResponse, ProjectRecord, ProjectSessionMutexDto, ProjectSessionMutexModeWire,
    ProjectWorktreeRecord, RecoverManagerTurnMode, RecoverManagerTurnRequest,
    SendManagerMessageRequest, StartBranchSessionRequest, StartTaskSessionRequest,
    UpdateSessionWorktreeRequest,
};
use beamshift_core::access::{
    AccessStore, AppendPermissionEventSpec, CreateAccessLinkSpec, LedgerEventType, Permission,
    PermissionScope, RoleId, SEEDED_OWNER_ROLE_NAME,
};
use beamshift_core::board::{BoardStore, NewTask, TaskId, TaskStatus, TaskTrack, TaskType};
use beamshift_core::board_event::BoardEventActor;
use beamshift_core::ledger::{ConversationId, ConversationKind, LedgerStore};
use beamshift_core::mcp_auth::McpSubject;
use beamshift_core::project::{NewProject, Project, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::task_checkout::TaskCheckoutStore;
use beamshift_core::task_claim::{ClaimIsolationMode, SubjectLiveness};
use beamshift_core::terminal::TabId;
use beamshift_core::worktree::{NewProjectWorktree, WorktreeId, WorktreeStore};
use beamshift_store::{AcquireTaskClaimInput, SqliteStore};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::{
    list_project_branches, prune_task_checkout, prune_task_checkout_with_runtime,
    start_branch_session, start_or_resume_task_session, start_or_resume_task_session_with_runtime,
};
use crate::api::ApiError;
use crate::api::tests::StopVmRouteFixture;
use crate::git_repos;
use crate::routes::build_router;
use crate::task_claims::{ClaimLivenessProbe, ClaimRuntime, LivenessBatchFuture};

fn map_api_err(err: &ApiError) -> Box<dyn Error> {
    format!("{}: {}", err.error_code(), err.message()).into()
}

struct ControlledLivenessProbe {
    states: Mutex<HashMap<McpSubject, SubjectLiveness>>,
    default_state: SubjectLiveness,
}

impl ControlledLivenessProbe {
    fn new(default_state: SubjectLiveness) -> Self {
        Self {
            states: Mutex::new(HashMap::new()),
            default_state,
        }
    }

    fn set(&self, subject: McpSubject, liveness: SubjectLiveness) {
        if let Ok(mut guard) = self.states.lock() {
            guard.extend([(subject, liveness)]);
        }
    }
}

impl ClaimLivenessProbe for ControlledLivenessProbe {
    fn probe_subjects<'a>(&'a self, subjects: &'a [McpSubject]) -> LivenessBatchFuture<'a> {
        let map = self.states.lock().map_or_else(
            |_| HashMap::new(),
            |guard| {
                subjects
                    .iter()
                    .map(|subject| {
                        let status = guard.get(subject).copied().unwrap_or(self.default_state);
                        (subject.clone(), status)
                    })
                    .collect()
            },
        );
        Box::pin(async move { map })
    }
}

struct TestHttpServer {
    addr: SocketAddr,
    shutdown: CancellationToken,
    task: JoinHandle<()>,
}

impl TestHttpServer {
    async fn start(app: axum::Router) -> Result<Self, Box<dyn Error>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let shutdown = CancellationToken::new();
        let token = shutdown.clone();
        let task = tokio::spawn(async move {
            let result = axum::serve(listener, app)
                .with_graceful_shutdown(async move { token.cancelled().await })
                .await;
            assert!(result.is_ok());
        });
        Ok(Self {
            addr,
            shutdown,
            task,
        })
    }

    async fn shutdown(self) -> Result<(), Box<dyn Error>> {
        self.shutdown.cancel();
        self.task.await?;
        Ok(())
    }
}

struct TestHttpResponse {
    status: StatusCode,
    headers: Vec<(String, String)>,
    body: String,
}

impl TestHttpResponse {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

async fn send_http(
    addr: SocketAddr,
    method: &str,
    uri: &str,
    cookie: Option<&str>,
    body: Option<&str>,
) -> Result<TestHttpResponse, Box<dyn Error>> {
    let mut stream = TcpStream::connect(addr).await?;
    let payload = body.unwrap_or("");
    let cookie_header = cookie
        .map(|value| format!("Cookie: {value}\r\n"))
        .unwrap_or_default();
    let content_type = if body.is_some() {
        "Content-Type: application/json\r\n"
    } else {
        ""
    };
    let raw_request = format!(
        "{method} {uri} HTTP/1.1\r\nHost: 127.0.0.1\r\n{cookie_header}{content_type}Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    stream.write_all(raw_request.as_bytes()).await?;
    stream.flush().await?;

    let mut raw = Vec::new();
    let bytes = stream.read_to_end(&mut raw).await?;
    assert!(bytes > 0);
    let text = String::from_utf8(raw)?;
    let (head, body_part) = text
        .split_once("\r\n\r\n")
        .ok_or("malformed HTTP response")?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().ok_or("missing HTTP status line")?;
    let code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .ok_or("missing HTTP status code")?
        .parse()?;
    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_owned(), value.trim().to_owned()));
        }
    }
    let decoded_body = if headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked")
    }) {
        decode_chunked_body(body_part)?
    } else {
        body_part.to_owned()
    };

    Ok(TestHttpResponse {
        status: StatusCode::from_u16(code)?,
        headers,
        body: decoded_body,
    })
}

fn decode_chunked_body(raw: &str) -> Result<String, Box<dyn Error>> {
    let mut rest = raw;
    let mut out = String::new();
    while let Some((len_hex, after_len)) = rest.split_once("\r\n") {
        let chunk_len = usize::from_str_radix(len_hex.trim(), 16)?;
        if chunk_len == 0 {
            break;
        }
        let chunk = after_len
            .get(..chunk_len)
            .ok_or("truncated chunked HTTP body")?;
        out.push_str(chunk);
        rest = after_len
            .get(chunk_len + 2..)
            .ok_or("missing CRLF after chunk")?;
    }
    Ok(out)
}

async fn issue_cookie_for_role(
    addr: SocketAddr,
    store: &SqliteStore,
    role_id: RoleId,
) -> Result<String, Box<dyn Error>> {
    let (_link, secret) = store.create_access_link(&CreateAccessLinkSpec {
        role_id,
        label: Some(String::from("test-session")),
        single_use: true,
        ttl_secs: Some(600),
        created_by_link_id: None,
    })?;
    let uri = format!("/auth/redeem?token={}", secret.expose_secret());
    let resp = send_http(addr, "GET", &uri, None, None).await?;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    let set_cookie = resp.header("set-cookie").ok_or("missing Set-Cookie")?;
    let cookie_pair = set_cookie
        .split(';')
        .next()
        .ok_or("empty Set-Cookie")?
        .to_owned();
    Ok(cookie_pair)
}

async fn send_authed_json(
    addr: SocketAddr,
    method: &str,
    uri: &str,
    cookie: &str,
    body: Option<&str>,
) -> Result<(StatusCode, String), Box<dyn Error>> {
    let resp = send_http(addr, method, uri, Some(cookie), body).await?;
    Ok((resp.status, resp.body))
}

fn run_git(dir: &Path, args: &[&str]) -> Result<(), Box<dyn Error>> {
    let output = Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(())
}

fn init_local_git_repo(dir: &Path) -> Result<(), Box<dyn Error>> {
    fs::create_dir_all(dir)?;
    run_git(dir, &["init", "-b", "main"])?;
    run_git(dir, &["config", "user.name", "Beamshift Test"])?;
    run_git(dir, &["config", "user.email", "test@beamshift.invalid"])?;
    fs::write(dir.join("README.md"), "initial\n")?;
    run_git(dir, &["add", "README.md"])?;
    run_git(dir, &["commit", "-m", "initial commit"])?;
    Ok(())
}

fn create_local_project(
    store: &SqliteStore,
    id: &str,
    root: &Path,
) -> Result<Project, Box<dyn Error>> {
    let project = store.create_project(&NewProject {
        id: ProjectId::new(id),
        name: format!("Project {id}"),
        root_path: root.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    Ok(project)
}

fn create_managed_git_project(
    data_dir: &Path,
    store: &SqliteStore,
    id: &str,
) -> Result<Project, Box<dyn Error>> {
    let pid = ProjectId::new(id);
    let bare = git_repos::init_bare_repo(data_dir, &pid, "main")?;
    let wt_id = WorktreeId::new(format!("wt-primary-{id}"));
    let wt = git_repos::create_worktree(data_dir, &bare, &pid, &wt_id, "main")?;
    let (project, _) = store.create_project_with_primary_worktree(
        &NewProject {
            id: pid.clone(),
            name: format!("Managed {id}"),
            root_path: bare.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::ManagedGit,
            remote_url: None,
        },
        &NewProjectWorktree {
            id: wt_id,
            project_id: pid,
            name: String::from("main"),
            branch: Some(String::from("main")),
            path: wt.path.to_string_lossy().into_owned(),
            is_primary: true,
        },
    )?;
    Ok(project)
}

fn create_ready_task(
    store: &SqliteStore,
    project_id: &ProjectId,
    title: &str,
    parent_task_id: Option<TaskId>,
) -> Result<TaskId, Box<dyn Error>> {
    let created = store.create_task_as(
        &NewTask {
            project_id: project_id.clone(),
            parent_task_id,
            milestone_id: None,
            title: title.to_owned(),
            description: String::new(),
            status: Some(TaskStatus::Ready),
            track: Some(TaskTrack::Manual),
            task_type: Some(TaskType::Feature),
        },
        &BoardEventActor::user(),
    )?;
    Ok(created.id)
}

fn grant_project_permission(
    store: &SqliteStore,
    role_id: RoleId,
    project_id: &ProjectId,
    permission: Permission,
) -> Result<(), Box<dyn Error>> {
    let event = store.append_permission_event(&AppendPermissionEventSpec {
        role_id,
        scope: PermissionScope::Project(project_id.clone()),
        permission,
        event_type: LedgerEventType::Granted,
        actor_link_id: None,
    })?;
    assert_eq!(event.role_id, role_id);
    Ok(())
}

fn build_claim_runtime(
    fixture: &StopVmRouteFixture,
    probe: Arc<ControlledLivenessProbe>,
) -> ClaimRuntime {
    ClaimRuntime::with_probe(
        Arc::clone(&fixture.context.store),
        probe,
        Some(Arc::clone(&fixture.context.daemon)),
        Some(Arc::clone(&fixture.context.mcp_auth)),
    )
}

async fn assert_plain_folder_rejects_checkouts(
    fixture: &StopVmRouteFixture,
    plain_proj: &Project,
    local_git_proj: &Project,
) -> Result<(), Box<dyn Error>> {
    let local_branches = list_project_branches(&fixture.context, &local_git_proj.id)
        .await
        .map_err(|err| map_api_err(&err))?;
    assert!(local_branches.git_backed);
    assert!(local_branches.branches.iter().any(|b| b == "main"));
    assert!(local_branches.branches.iter().any(|b| b == "feat/demo"));

    let plain_branches = list_project_branches(&fixture.context, &plain_proj.id)
        .await
        .map_err(|err| map_api_err(&err))?;
    assert!(!plain_branches.git_backed);
    assert!(plain_branches.branches.is_empty());

    let plain_task = create_ready_task(&fixture.context.store, &plain_proj.id, "Plain task", None)?;
    let probe = Arc::new(ControlledLivenessProbe::new(SubjectLiveness::Alive));
    let runtime = build_claim_runtime(fixture, probe);
    let plain_task_err = start_or_resume_task_session_with_runtime(
        &fixture.context,
        &runtime,
        &plain_proj.id,
        plain_task,
        StartTaskSessionRequest::default(),
        None,
        BoardEventActor::user(),
    )
    .await
    .err()
    .ok_or("plain local folder must reject task checkout launch")?;
    assert_eq!(plain_task_err.status_code(), StatusCode::BAD_REQUEST);
    assert_eq!(plain_task_err.error_code(), "git_repo_required");

    let plain_branch_err = start_branch_session(
        &fixture.context,
        &plain_proj.id,
        StartBranchSessionRequest {
            branch: Some(String::from("main")),
            ..StartBranchSessionRequest::default()
        },
        None,
    )
    .await
    .err()
    .ok_or("plain local folder must reject branch checkout launch")?;
    assert_eq!(plain_branch_err.status_code(), StatusCode::BAD_REQUEST);
    assert_eq!(plain_branch_err.error_code(), "git_repo_required");

    let branch_resp = start_branch_session(
        &fixture.context,
        &local_git_proj.id,
        StartBranchSessionRequest {
            branch: Some(String::from("main")),
            ..StartBranchSessionRequest::default()
        },
        None,
    )
    .await
    .map_err(|err| map_api_err(&err))?;
    assert!(Path::new(&branch_resp.worktree.path).is_dir());
    assert!(
        branch_resp
            .worktree
            .branch
            .as_deref()
            .is_some_and(|b| b.starts_with("session/")),
        "branch already checked out in primary local folder must allocate fresh session branch"
    );
    Ok(())
}

#[tokio::test]
async fn unified_local_git_and_managed_git_vs_plain_local_folder() -> Result<(), Box<dyn Error>> {
    let (fixture, defer_signal) = StopVmRouteFixture::new("beamshift-unified-git").await?;
    drop(defer_signal);

    let local_git_dir = fixture.dir.path.join("local-git");
    init_local_git_repo(&local_git_dir)?;
    run_git(&local_git_dir, &["branch", "feat/demo"])?;
    let marker = fixture.dir.path.join("fsmonitor-must-not-run");
    let hook_cmd = format!("sh -c 'touch \"{}\"'", marker.display());
    run_git(&local_git_dir, &["config", "core.fsmonitor", &hook_cmd])?;

    let plain_dir = fixture.dir.path.join("plain-local");
    fs::create_dir_all(&plain_dir)?;

    let local_git_proj =
        create_local_project(&fixture.context.store, "p-local-git", &local_git_dir)?;
    let plain_proj = create_local_project(&fixture.context.store, "p-plain", &plain_dir)?;
    let managed_proj = create_managed_git_project(
        &fixture.context.data_dir,
        &fixture.context.store,
        "p-managed",
    )?;

    assert!(git_repos::resolve_project_git_repo(&local_git_proj).is_some());
    assert!(git_repos::resolve_project_git_repo(&managed_proj).is_some());
    assert!(git_repos::resolve_project_git_repo(&plain_proj).is_none());
    assert!(
        !marker.exists(),
        "hardened git must not execute core.fsmonitor"
    );

    let server = TestHttpServer::start(build_router(Arc::clone(&fixture.context))).await?;
    let owner_role = fixture
        .context
        .store
        .get_role_by_name(SEEDED_OWNER_ROLE_NAME)?
        .ok_or("missing owner role")?;
    let cookie = issue_cookie_for_role(server.addr, &fixture.context.store, owner_role.id).await?;

    let (status, body) =
        send_authed_json(server.addr, "GET", "/api/projects", &cookie, None).await?;
    assert_eq!(status, StatusCode::OK);
    let listed: Vec<ProjectRecord> = serde_json::from_str(&body)?;
    let by_id: HashMap<&str, bool> = listed
        .iter()
        .map(|p| (p.id.as_str(), p.git_backed))
        .collect();
    assert_eq!(by_id.get("p-local-git"), Some(&true));
    assert_eq!(by_id.get("p-managed"), Some(&true));
    assert_eq!(by_id.get("p-plain"), Some(&false));

    assert_plain_folder_rejects_checkouts(&fixture, &plain_proj, &local_git_proj).await?;

    server.shutdown().await?;
    fixture.shutdown_context().await;
    Ok(())
}

async fn assert_parent_conflict_rolls_back(
    fixture: &StopVmRouteFixture,
    runtime: &ClaimRuntime,
    project_id: &ProjectId,
    parent_id: TaskId,
    sub_id: TaskId,
) -> Result<(), Box<dyn Error>> {
    let started_sub = start_or_resume_task_session_with_runtime(
        &fixture.context,
        runtime,
        project_id,
        sub_id,
        StartTaskSessionRequest::default(),
        None,
        BoardEventActor::user(),
    )
    .await
    .map_err(|err| map_api_err(&err))?;
    assert!(!started_sub.resumed);
    let board_after_sub = fixture.context.store.load_board(project_id)?;
    let parent_after_sub = board_after_sub
        .tasks
        .iter()
        .find(|t| t.id == parent_id)
        .ok_or("missing parent task")?;
    assert_eq!(
        parent_after_sub.status,
        TaskStatus::InProgress,
        "claiming a subtask must compute parent status as InProgress"
    );

    let wt_count_before = fixture.context.store.list_worktrees(project_id)?.len();
    let conv_count_before = fixture
        .context
        .store
        .list_conversations_by_kind(project_id, ConversationKind::Coding)?
        .len();
    let parent_conflict = start_or_resume_task_session_with_runtime(
        &fixture.context,
        runtime,
        project_id,
        parent_id,
        StartTaskSessionRequest::default(),
        None,
        BoardEventActor::user(),
    )
    .await
    .err()
    .ok_or("claiming parent while subtask is claimed must fail and roll back")?;
    assert_eq!(parent_conflict.status_code(), StatusCode::CONFLICT);
    assert!(
        fixture
            .context
            .store
            .get_task_checkout(parent_id)?
            .is_none()
    );
    assert_eq!(
        fixture.context.store.list_worktrees(project_id)?.len(),
        wt_count_before,
        "failed claim must roll back newly created worktree"
    );
    assert_eq!(
        fixture
            .context
            .store
            .list_conversations_by_kind(project_id, ConversationKind::Coding)?
            .len(),
        conv_count_before,
        "failed claim must roll back newly created conversation"
    );
    Ok(())
}

async fn assert_takeover_and_force_prune(
    fixture: &StopVmRouteFixture,
    runtime: &ClaimRuntime,
    probe: &ControlledLivenessProbe,
    project_id: &ProjectId,
    standalone_id: TaskId,
    started: &beamshift_contracts::StartTaskSessionResponse,
) -> Result<(), Box<dyn Error>> {
    let dirty_file = Path::new(&started.checkout.path).join("wip.txt");
    fs::write(&dirty_file, "uncommitted progress\n")?;

    probe.set(
        McpSubject::CodingConversation(ConversationId::new(started.conversation.id)),
        SubjectLiveness::Dead,
    );
    let resumed = start_or_resume_task_session_with_runtime(
        &fixture.context,
        runtime,
        project_id,
        standalone_id,
        StartTaskSessionRequest::default(),
        None,
        BoardEventActor::user(),
    )
    .await
    .map_err(|err| map_api_err(&err))?;
    assert!(resumed.resumed);
    assert_eq!(resumed.conversation.id, started.conversation.id);
    assert_eq!(resumed.checkout.worktree_id, started.checkout.worktree_id);
    assert_eq!(resumed.checkout.path, started.checkout.path);
    assert!(resumed.checkout.dirty);
    assert_eq!(fs::read_to_string(&dirty_file)?, "uncommitted progress\n");

    probe.set(
        McpSubject::CodingConversation(ConversationId::new(resumed.conversation.id)),
        SubjectLiveness::Dead,
    );

    let dirty_prune_err = prune_task_checkout_with_runtime(
        &fixture.context,
        runtime,
        project_id,
        standalone_id,
        true,
        false,
    )
    .await
    .err()
    .ok_or("non-force prune on dirty checkout must fail")?;
    assert_eq!(dirty_prune_err.status_code(), StatusCode::CONFLICT);
    assert_eq!(dirty_prune_err.error_code(), "worktree_dirty");

    prune_task_checkout_with_runtime(
        &fixture.context,
        runtime,
        project_id,
        standalone_id,
        true,
        true,
    )
    .await
    .map_err(|err| map_api_err(&err))?;
    assert!(!Path::new(&resumed.checkout.path).exists());
    assert!(
        fixture
            .context
            .store
            .get_task_checkout(standalone_id)?
            .is_none()
    );
    assert!(
        fixture
            .context
            .store
            .get_worktree(&WorktreeId::new(resumed.checkout.worktree_id))?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn task_session_lifecycle_auto_claim_duplicate_takeover_and_prune()
-> Result<(), Box<dyn Error>> {
    let (fixture, defer_signal) = StopVmRouteFixture::new("beamshift-task-lifecycle").await?;
    drop(defer_signal);

    let repo_dir = fixture.dir.path.join("repo");
    init_local_git_repo(&repo_dir)?;
    let project = create_local_project(&fixture.context.store, "proj-life", &repo_dir)?;
    let parent_id = create_ready_task(&fixture.context.store, &project.id, "Parent Epic", None)?;
    let sub_id = create_ready_task(
        &fixture.context.store,
        &project.id,
        "Subtask Worktree",
        Some(parent_id),
    )?;
    let standalone_id =
        create_ready_task(&fixture.context.store, &project.id, "Fix Vsock Loop", None)?;

    let probe = Arc::new(ControlledLivenessProbe::new(SubjectLiveness::Alive));
    let runtime = build_claim_runtime(&fixture, Arc::clone(&probe));

    let started = start_or_resume_task_session_with_runtime(
        &fixture.context,
        &runtime,
        &project.id,
        standalone_id,
        StartTaskSessionRequest::default(),
        None,
        BoardEventActor::user(),
    )
    .await
    .map_err(|err| map_api_err(&err))?;
    assert!(!started.resumed);
    assert_eq!(started.conversation.task_id, Some(standalone_id.as_i64()));
    assert!(
        started
            .checkout
            .branch
            .starts_with(&format!("task/{}-", standalone_id.as_i64()))
    );
    assert!(Path::new(&started.checkout.path).is_dir());

    let board_after_start = fixture.context.store.load_board(&project.id)?;
    let task_after_start = board_after_start
        .tasks
        .iter()
        .find(|t| t.id == standalone_id)
        .ok_or("missing standalone task")?;
    assert_eq!(task_after_start.status, TaskStatus::InProgress);

    assert_parent_conflict_rolls_back(&fixture, &runtime, &project.id, parent_id, sub_id).await?;

    let dup_err = start_or_resume_task_session_with_runtime(
        &fixture.context,
        &runtime,
        &project.id,
        standalone_id,
        StartTaskSessionRequest::default(),
        None,
        BoardEventActor::user(),
    )
    .await
    .err()
    .ok_or("duplicate launch while alive must fail")?;
    assert_eq!(dup_err.status_code(), StatusCode::CONFLICT);
    assert_eq!(dup_err.error_code(), "task_already_claimed");

    let prune_alive_err = prune_task_checkout_with_runtime(
        &fixture.context,
        &runtime,
        &project.id,
        standalone_id,
        true,
        false,
    )
    .await
    .err()
    .ok_or("pruning live checkout must fail")?;
    assert_eq!(prune_alive_err.status_code(), StatusCode::CONFLICT);
    assert_eq!(prune_alive_err.error_code(), "task_checkout_in_use");

    assert_takeover_and_force_prune(
        &fixture,
        &runtime,
        &probe,
        &project.id,
        standalone_id,
        &started,
    )
    .await?;

    fixture.shutdown_context().await;
    Ok(())
}

async fn assert_managed_blocks_manual_routes(
    addr: SocketAddr,
    cookie: &str,
) -> Result<(), Box<dyn Error>> {
    let (mutex_status, mutex_body) = send_authed_json(
        addr,
        "GET",
        "/api/projects/proj-mutex/sessions/mutex",
        cookie,
        None,
    )
    .await?;
    assert_eq!(mutex_status, StatusCode::OK);
    let mutex_dto: ProjectSessionMutexDto = serde_json::from_str(&mutex_body)?;
    assert_eq!(mutex_dto.mode, ProjectSessionMutexModeWire::ManagedActive);

    let (board_status, board_body) =
        send_authed_json(addr, "GET", "/api/projects/proj-mutex/board", cookie, None).await?;
    assert_eq!(board_status, StatusCode::OK);
    let board_snap: BoardSnapshot = serde_json::from_str(&board_body)?;
    assert_eq!(
        board_snap.session_mutex.mode,
        ProjectSessionMutexModeWire::ManagedActive
    );

    let local_shell_payload = serde_json::to_string(&OpenTabRequest::Local {
        worktree_id: None,
        branch: None,
        create_worktree: false,
        cols: 120,
        rows: 34,
    })?;
    let (local_status, local_body) = send_authed_json(
        addr,
        "POST",
        "/api/projects/proj-mutex/tabs",
        cookie,
        Some(&local_shell_payload),
    )
    .await?;
    assert_ne!(local_status, StatusCode::CONFLICT, "{local_body}");
    assert!(!local_body.contains("session_mutex_blocked"));

    let manual_chat_payload = serde_json::to_string(&CreateManagerConversationRequest {
        harness: None,
        model: None,
        reasoning_effort: None,
        worktree_id: None,
        branch: None,
        create_worktree: false,
        in_tree: true,
    })?;
    let (chat_status, chat_body) = send_authed_json(
        addr,
        "POST",
        "/api/projects/proj-mutex/sessions/conversations",
        cookie,
        Some(&manual_chat_payload),
    )
    .await?;
    assert_eq!(chat_status, StatusCode::CONFLICT);
    assert!(chat_body.contains("session_mutex_blocked"));

    let default_isolated_chat_payload = serde_json::to_string(&CreateManagerConversationRequest {
        harness: None,
        model: None,
        reasoning_effort: None,
        worktree_id: None,
        branch: None,
        create_worktree: false,
        in_tree: false,
    })?;
    let (isolated_status, isolated_body) = send_authed_json(
        addr,
        "POST",
        "/api/projects/proj-mutex/sessions/conversations",
        cookie,
        Some(&default_isolated_chat_payload),
    )
    .await?;
    assert_eq!(isolated_status, StatusCode::CREATED, "{isolated_body}");
    let isolated_created: beamshift_contracts::CreateManagerConversationResponse =
        serde_json::from_str(&isolated_body)?;
    assert!(isolated_created.conversation.worktree_id.is_some());
    Ok(())
}

async fn assert_manual_blocks_managed_launches(
    fixture: &StopVmRouteFixture,
    runtime: &ClaimRuntime,
) -> Result<(), Box<dyn Error>> {
    let repo_dir_2 = fixture.dir.path.join("repo-manual-blocks");
    init_local_git_repo(&repo_dir_2)?;
    let project_2 = create_local_project(&fixture.context.store, "proj-manual-blk", &repo_dir_2)?;
    let task_in_tree = create_ready_task(
        &fixture.context.store,
        &project_2.id,
        "InTree Claimed",
        None,
    )?;
    let task_managed = create_ready_task(
        &fixture.context.store,
        &project_2.id,
        "Managed Blocked",
        None,
    )?;

    let manual_conv = fixture.context.store.create_conversation_for_kind(
        &project_2.id,
        ConversationKind::Coding,
        None,
    )?;
    let vm_manual = beamshift_core::manager_session::VmId::parse("vm-manual-in-tree")?;
    crate::manager_vm::test_support::insert_tracked_vm_with_id(
        &fixture.context.manager_vms,
        manual_conv.id,
        vm_manual,
        false,
    )
    .await;

    let canonical_root = fs::canonicalize(&repo_dir_2)?
        .to_string_lossy()
        .into_owned();
    let acquired = fixture
        .context
        .store
        .acquire_task_claim(&AcquireTaskClaimInput {
            project_id: project_2.id.clone(),
            task_id: task_in_tree,
            isolation_mode: ClaimIsolationMode::InTree,
            canonical_path: Some(canonical_root),
            owner_subject: McpSubject::Tab(TabId::new("manualtab1234")),
            owner_label: String::from("Terminal #manualta"),
            force_takeover: false,
            existing_same_task_owner_liveness: None,
            expected_holder: None,
            write_guard: None,
            actor: BoardEventActor::user(),
        })?;
    assert_eq!(acquired.claim.task_id, task_in_tree);

    let blocked_task_err = start_or_resume_task_session_with_runtime(
        &fixture.context,
        runtime,
        &project_2.id,
        task_managed,
        StartTaskSessionRequest::default(),
        None,
        BoardEventActor::user(),
    )
    .await
    .err()
    .ok_or("managed task launch must be blocked while manual session is active")?;
    assert_eq!(blocked_task_err.status_code(), StatusCode::CONFLICT);
    assert_eq!(blocked_task_err.error_code(), "session_mutex_blocked");

    let blocked_branch_err = start_branch_session(
        &fixture.context,
        &project_2.id,
        StartBranchSessionRequest {
            branch: Some(String::from("main")),
            ..StartBranchSessionRequest::default()
        },
        None,
    )
    .await
    .err()
    .ok_or("branch checkout launch must be blocked while manual session is active")?;
    assert_eq!(blocked_branch_err.status_code(), StatusCode::CONFLICT);
    assert_eq!(blocked_branch_err.error_code(), "session_mutex_blocked");
    Ok(())
}

#[tokio::test]
async fn session_mutex_blocks_cross_mode_and_allows_parallel_managed() -> Result<(), Box<dyn Error>>
{
    let (fixture, defer_signal) = StopVmRouteFixture::new("beamshift-session-mutex").await?;
    drop(defer_signal);
    seed_test_pi_model(&fixture.context.store)?;

    let repo_dir = fixture.dir.path.join("repo-mutex");
    init_local_git_repo(&repo_dir)?;
    let project = create_local_project(&fixture.context.store, "proj-mutex", &repo_dir)?;
    let task_a = create_ready_task(&fixture.context.store, &project.id, "Task Alpha", None)?;
    let task_b = create_ready_task(&fixture.context.store, &project.id, "Task Beta", None)?;

    let server = TestHttpServer::start(build_router(Arc::clone(&fixture.context))).await?;
    let owner_role = fixture
        .context
        .store
        .get_role_by_name(SEEDED_OWNER_ROLE_NAME)?
        .ok_or("missing owner role")?;
    let cookie = issue_cookie_for_role(server.addr, &fixture.context.store, owner_role.id).await?;

    let probe = Arc::new(ControlledLivenessProbe::new(SubjectLiveness::Alive));
    let runtime = build_claim_runtime(&fixture, probe);

    let first_task = start_or_resume_task_session_with_runtime(
        &fixture.context,
        &runtime,
        &project.id,
        task_a,
        StartTaskSessionRequest::default(),
        None,
        BoardEventActor::user(),
    )
    .await
    .map_err(|err| map_api_err(&err))?;
    let second_task = start_or_resume_task_session_with_runtime(
        &fixture.context,
        &runtime,
        &project.id,
        task_b,
        StartTaskSessionRequest::default(),
        None,
        BoardEventActor::user(),
    )
    .await
    .map_err(|err| map_api_err(&err))?;
    assert_ne!(
        first_task.checkout.worktree_id,
        second_task.checkout.worktree_id
    );

    let conv_a = ConversationId::new(first_task.conversation.id);
    let vm_a = beamshift_core::manager_session::VmId::parse("vm-managed-a")?;
    crate::manager_vm::test_support::insert_tracked_vm_with_id(
        &fixture.context.manager_vms,
        conv_a,
        vm_a,
        false,
    )
    .await;

    assert_managed_blocks_manual_routes(server.addr, &cookie).await?;
    assert_manual_blocks_managed_launches(&fixture, &runtime).await?;

    server.shutdown().await?;
    fixture.shutdown_context().await;
    Ok(())
}

async fn assert_bare_role_forbidden(
    addr: SocketAddr,
    cookie: &str,
    task_id: TaskId,
) -> Result<(), Box<dyn Error>> {
    let (s_branches, _) = send_authed_json(
        addr,
        "GET",
        "/api/projects/proj-rbac/branches",
        cookie,
        None,
    )
    .await?;
    assert_eq!(s_branches, StatusCode::NOT_FOUND);

    let (s_mutex, _) = send_authed_json(
        addr,
        "GET",
        "/api/projects/proj-rbac/sessions/mutex",
        cookie,
        None,
    )
    .await?;
    assert_eq!(s_mutex, StatusCode::NOT_FOUND);

    let (s_start, _) = send_authed_json(
        addr,
        "POST",
        &format!("/api/projects/proj-rbac/tasks/{}/session", task_id.as_i64()),
        cookie,
        Some("{}"),
    )
    .await?;
    assert_eq!(s_start, StatusCode::NOT_FOUND);

    let (s_prune, _) = send_authed_json(
        addr,
        "DELETE",
        &format!(
            "/api/projects/proj-rbac/tasks/{}/checkout",
            task_id.as_i64()
        ),
        cookie,
        None,
    )
    .await?;
    assert_eq!(s_prune, StatusCode::NOT_FOUND);

    let (s_branch_start, _) = send_authed_json(
        addr,
        "POST",
        "/api/projects/proj-rbac/sessions/branch",
        cookie,
        Some("{}"),
    )
    .await?;
    assert_eq!(s_branch_start, StatusCode::NOT_FOUND);
    Ok(())
}

#[tokio::test]
async fn rbac_enforced_on_task_sessions_branches_and_mutex_routes() -> Result<(), Box<dyn Error>> {
    let (fixture, defer_signal) = StopVmRouteFixture::new("beamshift-task-sessions-rbac").await?;
    drop(defer_signal);

    let repo_dir = fixture.dir.path.join("repo-rbac");
    init_local_git_repo(&repo_dir)?;
    let project = create_local_project(&fixture.context.store, "proj-rbac", &repo_dir)?;
    let task_id = create_ready_task(&fixture.context.store, &project.id, "RBAC Task", None)?;

    let server = TestHttpServer::start(build_router(Arc::clone(&fixture.context))).await?;
    let bare_role = fixture.context.store.create_role("No Perms")?;
    let bare_cookie =
        issue_cookie_for_role(server.addr, &fixture.context.store, bare_role.id).await?;
    assert_bare_role_forbidden(server.addr, &bare_cookie, task_id).await?;

    let partial_role = fixture.context.store.create_role("Board And Vm Only")?;
    grant_project_permission(
        &fixture.context.store,
        partial_role.id,
        &project.id,
        Permission::ProjectBoardWrite,
    )?;
    grant_project_permission(
        &fixture.context.store,
        partial_role.id,
        &project.id,
        Permission::ProjectVmUse,
    )?;
    let partial_cookie =
        issue_cookie_for_role(server.addr, &fixture.context.store, partial_role.id).await?;

    let (s_partial_start, _) = send_authed_json(
        server.addr,
        "POST",
        &format!("/api/projects/proj-rbac/tasks/{}/session", task_id.as_i64()),
        &partial_cookie,
        Some("{}"),
    )
    .await?;
    assert_eq!(
        s_partial_start,
        StatusCode::NOT_FOUND,
        "missing ProjectWorktreesWrite must return 404"
    );

    let (s_partial_mutex, _) = send_authed_json(
        server.addr,
        "GET",
        "/api/projects/proj-rbac/sessions/mutex",
        &partial_cookie,
        None,
    )
    .await?;
    assert_eq!(s_partial_mutex, StatusCode::OK);

    grant_project_permission(
        &fixture.context.store,
        partial_role.id,
        &project.id,
        Permission::ProjectWorktreesRead,
    )?;
    let (s_branches_ok, branches_body) = send_authed_json(
        server.addr,
        "GET",
        "/api/projects/proj-rbac/branches",
        &partial_cookie,
        None,
    )
    .await?;
    assert_eq!(s_branches_ok, StatusCode::OK);
    let parsed_branches: ProjectBranchesResponse = serde_json::from_str(&branches_body)?;
    assert!(parsed_branches.git_backed);

    server.shutdown().await?;
    fixture.shutdown_context().await;
    Ok(())
}

#[tokio::test]
async fn real_probe_start_task_wakes_blocks_duplicates_and_preserves_conversation_on_resume()
-> Result<(), Box<dyn Error>> {
    let (fixture, defer_signal) = StopVmRouteFixture::new("beamshift-real-probe-task").await?;
    drop(defer_signal);

    let repo_dir = fixture.dir.path.join("repo-real-probe");
    init_local_git_repo(&repo_dir)?;
    let project = create_local_project(&fixture.context.store, "proj-real-probe", &repo_dir)?;
    let task_id = create_ready_task(&fixture.context.store, &project.id, "Real Probe Task", None)?;

    let started = start_or_resume_task_session(
        &fixture.context,
        &project.id,
        task_id,
        StartTaskSessionRequest::default(),
        None,
        BoardEventActor::user(),
    )
    .await
    .map_err(|err| map_api_err(&err))?;

    let conv_id = ConversationId::new(started.conversation.id);
    assert!(fixture.context.manager_runner.is_busy(conv_id));
    assert!(started.claim.owner_alive);
    assert_eq!(started.claim.liveness, ClaimLivenessWire::Alive);

    let blocks_after_start = fixture.context.store.list_blocks(conv_id)?;
    assert!(blocks_after_start.iter().any(|block| {
        matches!(
            &block.payload,
            beamshift_core::ledger::BlockPayload::Text {
                role: beamshift_core::ledger::Role::User,
                content,
                ..
            } if content.contains("Real Probe Task")
        )
    }));

    let dup_err = start_or_resume_task_session(
        &fixture.context,
        &project.id,
        task_id,
        StartTaskSessionRequest::default(),
        None,
        BoardEventActor::user(),
    )
    .await
    .err()
    .ok_or("second start_task while woken must fail with task_already_claimed")?;
    assert_eq!(dup_err.status_code(), StatusCode::CONFLICT);
    assert_eq!(dup_err.error_code(), "task_already_claimed");

    let mutex_dto =
        crate::session_mutex::evaluate_project_session_mutex_dto(&fixture.context, &project).await;
    assert_eq!(mutex_dto.mode, ProjectSessionMutexModeWire::ManagedActive);

    let dirty_file = Path::new(&started.checkout.path).join("wip-real.txt");
    fs::write(&dirty_file, "preserved dirty work\n")?;
    fixture.context.manager_runner.forget_conversation(conv_id);

    let resumed = start_or_resume_task_session(
        &fixture.context,
        &project.id,
        task_id,
        StartTaskSessionRequest::default(),
        None,
        BoardEventActor::user(),
    )
    .await
    .map_err(|err| map_api_err(&err))?;
    assert!(resumed.resumed);
    assert_eq!(resumed.conversation.id, started.conversation.id);
    assert_eq!(resumed.claim.liveness, ClaimLivenessWire::Alive);
    assert_eq!(fs::read_to_string(&dirty_file)?, "preserved dirty work\n");

    let revocations = fixture
        .context
        .store
        .list_unacknowledged_claim_revocations(
            &project.id,
            &McpSubject::CodingConversation(conv_id),
            Some(task_id),
        )?;
    assert!(revocations.is_empty());

    fixture.shutdown_context().await;
    Ok(())
}

async fn start_owner_test_server(
    context: &Arc<crate::routes::ServerContext>,
) -> Result<(TestHttpServer, String), Box<dyn Error>> {
    let server = TestHttpServer::start(build_router(Arc::clone(context))).await?;
    let owner_role = context
        .store
        .get_role_by_name(SEEDED_OWNER_ROLE_NAME)?
        .ok_or("missing owner role")?;
    let cookie = issue_cookie_for_role(server.addr, &context.store, owner_role.id).await?;
    Ok((server, cookie))
}

async fn assert_conflict_json(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    cookie: &str,
    body: Option<&str>,
    expected_code: &str,
) -> Result<(), Box<dyn Error>> {
    let (status, resp) = send_authed_json(addr, method, path, cookie, body).await?;
    assert_eq!(status, StatusCode::CONFLICT, "unexpected response: {resp}");
    assert!(
        resp.contains(expected_code),
        "expected {expected_code} in {resp}"
    );
    Ok(())
}

async fn assert_task_checkout_fork_and_superseded_rejected(
    context: &Arc<crate::routes::ServerContext>,
    addr: std::net::SocketAddr,
    cookie: &str,
    project_id: &ProjectId,
    task_conv_id: i64,
    task_wt_id: &str,
) -> Result<(), Box<dyn Error>> {
    let fork_body = serde_json::to_string(&ForkManagerContinuationRequest {
        kind: ForkManagerContinuationKind::NewThread {
            up_to_block_id: None,
            content: None,
        },
        harness: None,
        model: None,
        reasoning_effort: None,
    })?;
    assert_conflict_json(
        addr,
        "POST",
        &format!(
            "/api/projects/{}/sessions/conversations/{task_conv_id}/fork",
            project_id.as_str()
        ),
        cookie,
        Some(&fork_body),
        "task_checkout_exclusive",
    )
    .await?;

    let superseded_conv = context.store.create_conversation_for_kind(
        project_id,
        ConversationKind::Coding,
        Some(&WorktreeId::new(task_wt_id)),
    )?;
    let mutex_ctx = crate::session_mutex::SessionMutexContext::from_context(context);
    let sup_err = crate::session_mutex::enforce_coding_conversation_launch_guards(
        &mutex_ctx,
        project_id,
        Some(superseded_conv.id),
    )
    .await
    .err()
    .ok_or("superseded conversation must be rejected")?;
    assert_eq!(sup_err.status_code(), StatusCode::CONFLICT);
    assert_eq!(sup_err.error_code(), "task_checkout_superseded");
    Ok(())
}

#[tokio::test]
async fn task_checkout_exclusivity_enforced_across_tabs_sessions_switches_forks_and_superseded()
-> Result<(), Box<dyn Error>> {
    let (fixture, defer_signal) = StopVmRouteFixture::new("beamshift-tc-exclusive").await?;
    drop(defer_signal);

    let repo_dir = fixture.dir.path.join("repo-excl");
    init_local_git_repo(&repo_dir)?;
    let project = create_local_project(&fixture.context.store, "proj-excl", &repo_dir)?;
    let task_id = create_ready_task(&fixture.context.store, &project.id, "Exclusive Task", None)?;
    let (server, cookie) = start_owner_test_server(&fixture.context).await?;

    let started = start_or_resume_task_session(
        &fixture.context,
        &project.id,
        task_id,
        StartTaskSessionRequest::default(),
        None,
        BoardEventActor::user(),
    )
    .await
    .map_err(|err| map_api_err(&err))?;
    let task_wt_id = started.checkout.worktree_id.clone();

    let tab_body = serde_json::to_string(&OpenTabRequest::Local {
        worktree_id: Some(task_wt_id.clone()),
        branch: None,
        create_worktree: false,
        cols: 80,
        rows: 24,
    })?;
    let (local_status, local_body) = send_authed_json(
        server.addr,
        "POST",
        "/api/projects/proj-excl/tabs",
        &cookie,
        Some(&tab_body),
    )
    .await?;
    assert_ne!(local_status, StatusCode::CONFLICT, "{local_body}");
    assert!(!local_body.contains("task_checkout_exclusive"));

    let create_conv_body = serde_json::to_string(&CreateManagerConversationRequest {
        harness: None,
        model: None,
        reasoning_effort: None,
        worktree_id: Some(task_wt_id.clone()),
        branch: None,
        create_worktree: false,
        in_tree: false,
    })?;
    assert_conflict_json(
        server.addr,
        "POST",
        "/api/projects/proj-excl/sessions/conversations",
        &cookie,
        Some(&create_conv_body),
        "task_checkout_exclusive",
    )
    .await?;

    let other_conv = fixture.context.store.create_conversation_for_kind(
        &project.id,
        ConversationKind::Coding,
        None,
    )?;
    let switch_body = serde_json::to_string(&UpdateSessionWorktreeRequest {
        worktree_id: Some(task_wt_id.clone()),
        branch: None,
        create_worktree: false,
    })?;
    assert_conflict_json(
        server.addr,
        "PATCH",
        &format!(
            "/api/projects/proj-excl/sessions/conversations/{}/worktree",
            other_conv.id.as_i64()
        ),
        &cookie,
        Some(&switch_body),
        "task_checkout_exclusive",
    )
    .await?;

    assert_task_checkout_fork_and_superseded_rejected(
        &fixture.context,
        server.addr,
        &cookie,
        &project.id,
        started.conversation.id,
        &task_wt_id,
    )
    .await?;

    server.shutdown().await?;
    fixture.shutdown_context().await;
    Ok(())
}

fn seed_test_pi_model(store: &SqliteStore) -> Result<(), Box<dyn Error>> {
    let pi = beamshift_contracts::HarnessId::parse("pi")?;
    let seeded =
        beamshift_core::manager_catalog::ManagerCatalogStore::replace_harness_models_if_allowed(
            store,
            &pi,
            beamshift_core::manager_catalog::CatalogWriteGate::Unconditional,
            &[beamshift_core::manager_catalog::CatalogModel {
                harness: pi.clone(),
                id: String::from("test-model"),
                name: String::from("Test Model"),
                provider: Some(String::from("test")),
                context: None,
                default_effort: beamshift_core::ledger::ReasoningEffort::Medium,
                supported_efforts: vec![beamshift_core::ledger::ReasoningEffort::Medium],
            }],
        )?;
    assert!(seeded);
    Ok(())
}

#[tokio::test]
async fn pruned_task_checkout_marks_conversation_pruned_and_blocks_send_recover_fork_and_startup()
-> Result<(), Box<dyn Error>> {
    let (fixture, defer_signal) = StopVmRouteFixture::new("beamshift-pruned-conv").await?;
    drop(defer_signal);
    seed_test_pi_model(&fixture.context.store)?;

    let repo_dir = fixture.dir.path.join("repo-pruned");
    init_local_git_repo(&repo_dir)?;
    let project = create_local_project(&fixture.context.store, "proj-pruned", &repo_dir)?;
    let task_id = create_ready_task(&fixture.context.store, &project.id, "Pruned Task", None)?;
    let (server, cookie) = start_owner_test_server(&fixture.context).await?;

    let started = start_or_resume_task_session(
        &fixture.context,
        &project.id,
        task_id,
        StartTaskSessionRequest::default(),
        None,
        BoardEventActor::user(),
    )
    .await
    .map_err(|err| map_api_err(&err))?;
    let conv_id = ConversationId::new(started.conversation.id);
    fixture.context.manager_runner.forget_conversation(conv_id);

    prune_task_checkout(&fixture.context, &project.id, task_id, true, false)
        .await
        .map_err(|err| map_api_err(&err))?;

    let conv = fixture
        .context
        .store
        .get_conversation(conv_id)?
        .ok_or("pruned conversation history must remain")?;
    assert!(conv.checkout_pruned);
    assert_eq!(conv.worktree_id, None);

    let msg_body = serde_json::to_string(&SendManagerMessageRequest {
        conversation_id: Some(conv_id.as_i64()),
        content: String::from("do not run in primary checkout"),
        attachment_ids: Vec::new(),
        delivery_mode: beamshift_contracts::MessageDeliveryMode::Queue,
        harness: None,
        model: None,
        reasoning_effort: None,
        draft_revision: None,
        draft_target_id: None,
    })?;
    assert_conflict_json(
        server.addr,
        "POST",
        &format!(
            "/api/projects/proj-pruned/sessions/conversations/{}/messages",
            conv_id.as_i64()
        ),
        &cookie,
        Some(&msg_body),
        "checkout_pruned",
    )
    .await?;

    let recover_body = serde_json::to_string(&RecoverManagerTurnRequest {
        mode: RecoverManagerTurnMode::Retry,
        target_block_id: 1,
    })?;
    assert_conflict_json(
        server.addr,
        "POST",
        &format!(
            "/api/projects/proj-pruned/sessions/conversations/{}/recover",
            conv_id.as_i64()
        ),
        &cookie,
        Some(&recover_body),
        "checkout_pruned",
    )
    .await?;

    let fork_body = serde_json::to_string(&ForkManagerContinuationRequest {
        kind: ForkManagerContinuationKind::NewThread {
            up_to_block_id: None,
            content: None,
        },
        harness: None,
        model: None,
        reasoning_effort: None,
    })?;
    assert_conflict_json(
        server.addr,
        "POST",
        &format!(
            "/api/projects/proj-pruned/sessions/conversations/{}/fork",
            conv_id.as_i64()
        ),
        &cookie,
        Some(&fork_body),
        "checkout_pruned",
    )
    .await?;

    let mutex_ctx = crate::session_mutex::SessionMutexContext::from_context(&fixture.context);
    fixture
        .context
        .manager_runner
        .wake_pending_conversations_on_startup(&mutex_ctx)
        .await;
    assert!(!fixture.context.manager_runner.is_busy(conv_id));

    server.shutdown().await?;
    fixture.shutdown_context().await;
    Ok(())
}

#[tokio::test]
async fn managed_git_default_session_excludes_task_checkouts_and_sets_is_task_checkout()
-> Result<(), Box<dyn Error>> {
    let (fixture, defer_signal) = StopVmRouteFixture::new("beamshift-mg-default-wt").await?;
    drop(defer_signal);

    let pid = ProjectId::new("proj-mg-def");
    let bare = git_repos::init_bare_repo(&fixture.context.data_dir, &pid, "main")?;
    let project = fixture.context.store.create_project(&NewProject {
        id: pid.clone(),
        name: String::from("Managed Default"),
        root_path: bare.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::ManagedGit,
        remote_url: None,
    })?;
    let primary_wt_id = WorktreeId::new("wt-primary-mg");
    let primary_git = git_repos::create_worktree(
        &fixture.context.data_dir,
        &bare,
        &pid,
        &primary_wt_id,
        "main",
    )?;
    let primary_wt = fixture.context.store.create_worktree(&NewProjectWorktree {
        id: primary_wt_id.clone(),
        project_id: pid.clone(),
        name: String::from("main"),
        branch: Some(String::from("main")),
        path: primary_git.path.to_string_lossy().into_owned(),
        is_primary: true,
    })?;

    let task_id = create_ready_task(
        &fixture.context.store,
        &project.id,
        "Task Checkout MG",
        None,
    )?;
    let started = start_or_resume_task_session(
        &fixture.context,
        &project.id,
        task_id,
        StartTaskSessionRequest::default(),
        None,
        BoardEventActor::user(),
    )
    .await
    .map_err(|err| map_api_err(&err))?;

    let (server, cookie) = start_owner_test_server(&fixture.context).await?;

    let (wt_status, wt_body) = send_authed_json(
        server.addr,
        "GET",
        "/api/projects/proj-mg-def/worktrees",
        &cookie,
        None,
    )
    .await?;
    assert_eq!(wt_status, StatusCode::OK);
    let wt_records: Vec<ProjectWorktreeRecord> = serde_json::from_str(&wt_body)?;
    assert!(
        wt_records
            .iter()
            .any(|wt| wt.id == started.checkout.worktree_id && wt.task_id == Some(task_id.as_i64()))
    );
    assert!(
        wt_records
            .iter()
            .any(|wt| wt.id == primary_wt.id.as_str() && wt.task_id.is_none())
    );

    seed_test_pi_model(&fixture.context.store)?;

    let create_body = serde_json::to_string(&CreateManagerConversationRequest {
        harness: None,
        model: None,
        reasoning_effort: None,
        worktree_id: None,
        branch: None,
        create_worktree: false,
        in_tree: false,
    })?;
    let (create_status, create_resp) = send_authed_json(
        server.addr,
        "POST",
        "/api/projects/proj-mg-def/sessions/conversations",
        &cookie,
        Some(&create_body),
    )
    .await?;
    assert_eq!(create_status, StatusCode::CREATED);
    let created: beamshift_contracts::CreateManagerConversationResponse =
        serde_json::from_str(&create_resp)?;
    assert_eq!(
        created.conversation.worktree_id.as_deref(),
        Some(primary_wt.id.as_str())
    );

    server.shutdown().await?;
    fixture.shutdown_context().await;
    Ok(())
}

#[tokio::test]
async fn prune_missing_dir_succeeds_and_unavailable_git_fails_closed_for_prune_and_project_delete()
-> Result<(), Box<dyn Error>> {
    let (fixture, defer_signal) = StopVmRouteFixture::new("beamshift-prune-fail-closed").await?;
    drop(defer_signal);

    let repo_dir = fixture.dir.path.join("repo-missing-wt");
    init_local_git_repo(&repo_dir)?;
    let project = create_local_project(&fixture.context.store, "proj-miss-wt", &repo_dir)?;
    let task_missing = create_ready_task(
        &fixture.context.store,
        &project.id,
        "Missing Dir Task",
        None,
    )?;
    let task_nogit =
        create_ready_task(&fixture.context.store, &project.id, "No Git Dir Task", None)?;

    let started_missing = start_or_resume_task_session(
        &fixture.context,
        &project.id,
        task_missing,
        StartTaskSessionRequest::default(),
        None,
        BoardEventActor::user(),
    )
    .await
    .map_err(|err| map_api_err(&err))?;
    fixture
        .context
        .manager_runner
        .forget_conversation(ConversationId::new(started_missing.conversation.id));
    fs::remove_dir_all(&started_missing.checkout.path)?;
    prune_task_checkout(&fixture.context, &project.id, task_missing, true, false)
        .await
        .map_err(|err| map_api_err(&err))?;

    let started_nogit = start_or_resume_task_session(
        &fixture.context,
        &project.id,
        task_nogit,
        StartTaskSessionRequest::default(),
        None,
        BoardEventActor::user(),
    )
    .await
    .map_err(|err| map_api_err(&err))?;
    fixture
        .context
        .manager_runner
        .forget_conversation(ConversationId::new(started_nogit.conversation.id));

    fs::remove_dir_all(repo_dir.join(".git"))?;

    let prune_err = prune_task_checkout(&fixture.context, &project.id, task_nogit, true, false)
        .await
        .err()
        .ok_or("non-force prune must fail closed when .git is unavailable")?;
    assert_eq!(prune_err.status_code(), StatusCode::CONFLICT);
    assert_eq!(prune_err.error_code(), "git_repo_unavailable");

    let server = TestHttpServer::start(build_router(Arc::clone(&fixture.context))).await?;
    let owner_role = fixture
        .context
        .store
        .get_role_by_name(SEEDED_OWNER_ROLE_NAME)?
        .ok_or("missing owner role")?;
    let cookie = issue_cookie_for_role(server.addr, &fixture.context.store, owner_role.id).await?;

    let (del_status, del_body) = send_authed_json(
        server.addr,
        "DELETE",
        "/api/projects/proj-miss-wt?delete_files=1",
        &cookie,
        None,
    )
    .await?;
    assert_eq!(del_status, StatusCode::CONFLICT);
    assert!(del_body.contains("project_has_dirty_worktrees"));

    prune_task_checkout(&fixture.context, &project.id, task_nogit, true, true)
        .await
        .map_err(|err| map_api_err(&err))?;
    assert!(!Path::new(&started_nogit.checkout.path).exists());

    server.shutdown().await?;
    fixture.shutdown_context().await;
    Ok(())
}

fn git_head_oid(repo_dir: &Path) -> Result<String, Box<dyn Error>> {
    let out = Command::new("git")
        .current_dir(repo_dir)
        .args(["rev-parse", "HEAD"])
        .output()?;
    assert!(out.status.success());
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn seed_divergent_branch(repo_dir: &Path, branch: &str) -> Result<String, Box<dyn Error>> {
    let main_oid = git_head_oid(repo_dir)?;
    assert!(
        Command::new("git")
            .current_dir(repo_dir)
            .args(["checkout", "-b", branch])
            .output()?
            .status
            .success()
    );
    fs::write(repo_dir.join("release.txt"), "release commit\n")?;
    assert!(
        Command::new("git")
            .current_dir(repo_dir)
            .args(["add", "release.txt"])
            .output()?
            .status
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(repo_dir)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "release",
            ])
            .output()?
            .status
            .success()
    );
    let release_oid = git_head_oid(repo_dir)?;
    assert_ne!(main_oid, release_oid);
    assert!(
        Command::new("git")
            .current_dir(repo_dir)
            .args(["checkout", "main"])
            .output()?
            .status
            .success()
    );
    Ok(release_oid)
}

#[tokio::test]
async fn delete_task_blocks_live_claim_and_cleans_up_idle_checkout_and_base_branch_honored()
-> Result<(), Box<dyn Error>> {
    let (fixture, defer_signal) = StopVmRouteFixture::new("beamshift-del-and-base").await?;
    drop(defer_signal);

    let repo_dir = fixture.dir.path.join("repo-del-base");
    init_local_git_repo(&repo_dir)?;
    let release_oid = seed_divergent_branch(&repo_dir, "release")?;

    let project = create_local_project(&fixture.context.store, "proj-del-base", &repo_dir)?;
    let task_id = create_ready_task(
        &fixture.context.store,
        &project.id,
        "Base Branch Task",
        None,
    )?;

    let pre_branch =
        beamshift_core::task_checkout::build_task_branch_name(task_id, "Base Branch Task");
    assert!(
        Command::new("git")
            .current_dir(&repo_dir)
            .args(["branch", &pre_branch, "main"])
            .output()?
            .status
            .success()
    );

    let started = start_or_resume_task_session(
        &fixture.context,
        &project.id,
        task_id,
        StartTaskSessionRequest {
            base_branch: Some(String::from("release")),
            ..StartTaskSessionRequest::default()
        },
        None,
        BoardEventActor::user(),
    )
    .await
    .map_err(|err| map_api_err(&err))?;

    assert_ne!(started.checkout.branch, pre_branch);
    assert_eq!(
        git_head_oid(Path::new(&started.checkout.path))?,
        release_oid
    );

    let (server, cookie) = start_owner_test_server(&fixture.context).await?;
    assert_conflict_json(
        server.addr,
        "DELETE",
        &format!("/api/tasks/{}", task_id.as_i64()),
        &cookie,
        None,
        "task_claimed",
    )
    .await?;

    let conv_id = ConversationId::new(started.conversation.id);
    fixture.context.manager_runner.forget_conversation(conv_id);
    let (del_ok_status, _) = send_authed_json(
        server.addr,
        "DELETE",
        &format!("/api/tasks/{}", task_id.as_i64()),
        &cookie,
        None,
    )
    .await?;
    assert_eq!(del_ok_status, StatusCode::NO_CONTENT);
    assert!(Path::new(&started.checkout.path).is_dir());
    let conv_after = fixture
        .context
        .store
        .get_conversation(conv_id)?
        .ok_or("conversation should remain after task deletion")?;
    assert!(conv_after.checkout_pruned);

    assert_delete_task_with_delete_files_removes_checkout(&fixture, &project, server.addr, &cookie)
        .await?;

    server.shutdown().await?;
    fixture.shutdown_context().await;
    Ok(())
}

async fn assert_delete_task_with_delete_files_removes_checkout(
    fixture: &StopVmRouteFixture,
    project: &Project,
    addr: std::net::SocketAddr,
    cookie: &str,
) -> Result<(), Box<dyn Error>> {
    let task_id = create_ready_task(
        &fixture.context.store,
        &project.id,
        "Delete Files Task",
        None,
    )?;
    let started = start_or_resume_task_session(
        &fixture.context,
        &project.id,
        task_id,
        StartTaskSessionRequest::default(),
        None,
        BoardEventActor::user(),
    )
    .await
    .map_err(|err| map_api_err(&err))?;
    fixture
        .context
        .manager_runner
        .forget_conversation(ConversationId::new(started.conversation.id));
    let (status, _) = send_authed_json(
        addr,
        "DELETE",
        &format!("/api/tasks/{}?delete_files=1", task_id.as_i64()),
        cookie,
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(!Path::new(&started.checkout.path).exists());
    Ok(())
}

#[tokio::test]
async fn evicting_vm_holds_mutex_and_claim_and_unknown_liveness_wire() -> Result<(), Box<dyn Error>>
{
    let (fixture, defer_signal) = StopVmRouteFixture::new("beamshift-evicting-unknown").await?;
    drop(defer_signal);

    let repo_dir = fixture.dir.path.join("repo-evicting");
    init_local_git_repo(&repo_dir)?;
    let project = create_local_project(&fixture.context.store, "proj-evicting", &repo_dir)?;
    let task_id = create_ready_task(&fixture.context.store, &project.id, "Evicting Task", None)?;

    let started = start_or_resume_task_session(
        &fixture.context,
        &project.id,
        task_id,
        StartTaskSessionRequest::default(),
        None,
        BoardEventActor::user(),
    )
    .await
    .map_err(|err| map_api_err(&err))?;
    let conv_id = ConversationId::new(started.conversation.id);
    fixture.context.manager_runner.forget_conversation(conv_id);

    let evicting_vm_id = beamshift_core::manager_session::VmId::parse("vm-evicting-1")?;
    crate::manager_vm::test_support::insert_evicting_vm(
        &fixture.context.manager_vms,
        conv_id,
        evicting_vm_id,
    )
    .await;

    let mutex_evicting =
        crate::session_mutex::evaluate_project_session_mutex_dto(&fixture.context, &project).await;
    assert_eq!(
        mutex_evicting.mode,
        ProjectSessionMutexModeWire::ManagedActive
    );

    let live_runtime = ClaimRuntime::from_context(&fixture.context);
    let liveness_evicting = crate::task_claims::probe_subject(
        live_runtime.liveness.as_ref(),
        &McpSubject::CodingConversation(conv_id),
    )
    .await;
    assert_eq!(liveness_evicting, SubjectLiveness::Alive);

    let unknown_probe = Arc::new(ControlledLivenessProbe::new(SubjectLiveness::Unknown));
    let unknown_runtime = build_claim_runtime(&fixture, unknown_probe);
    let stored_claim = fixture
        .context
        .store
        .get_task_claim(task_id)?
        .ok_or("missing claim")?;
    let unknown_claim_dto =
        crate::task_claims::build_claim_dto(&unknown_runtime, &stored_claim).await;
    assert_eq!(unknown_claim_dto.liveness, ClaimLivenessWire::Unknown);
    assert!(!unknown_claim_dto.owner_alive);

    fixture.shutdown_context().await;
    Ok(())
}

#[tokio::test]
async fn mutex_blocks_recover_fork_and_startup_wake() -> Result<(), Box<dyn Error>> {
    let (fixture, defer_signal) = StopVmRouteFixture::new("beamshift-mutex-gaps").await?;
    drop(defer_signal);

    let repo_dir = fixture.dir.path.join("repo-gaps-2");
    init_local_git_repo(&repo_dir)?;
    let project = create_local_project(&fixture.context.store, "proj-gaps-2", &repo_dir)?;

    let wt_id = WorktreeId::new("wt-branch-gap");
    let wt_created = git_repos::create_worktree(
        &fixture.context.data_dir,
        &repo_dir.join(".git"),
        &project.id,
        &wt_id,
        "feat/gap",
    )?;
    let wt_rec = fixture.context.store.create_worktree(&NewProjectWorktree {
        id: wt_id.clone(),
        project_id: project.id.clone(),
        name: String::from("feat/gap"),
        branch: Some(String::from("feat/gap")),
        path: wt_created.path.to_string_lossy().into_owned(),
        is_primary: false,
    })?;
    let managed_conv = fixture.context.store.create_conversation_for_kind(
        &project.id,
        ConversationKind::Coding,
        Some(&wt_rec.id),
    )?;
    let user_block_ids = fixture.context.store.append_blocks(
        managed_conv.id,
        &[beamshift_core::ledger::NewBlock::visible(
            beamshift_core::ledger::BlockPayload::Text {
                role: beamshift_core::ledger::Role::User,
                content: String::from("pending work"),
                queued_from: None,
            },
        )],
    )?;
    let user_block_id = user_block_ids[0];

    let manual_conv = fixture.context.store.create_conversation_for_kind(
        &project.id,
        ConversationKind::Coding,
        None,
    )?;
    let manual_vm_id = beamshift_core::manager_session::VmId::parse("vm-manual-gap")?;
    crate::manager_vm::test_support::insert_tracked_vm_with_id(
        &fixture.context.manager_vms,
        manual_conv.id,
        manual_vm_id,
        false,
    )
    .await;

    let mutex_ctx = crate::session_mutex::SessionMutexContext::from_context(&fixture.context);
    fixture
        .context
        .manager_runner
        .wake_pending_conversations_on_startup(&mutex_ctx)
        .await;
    assert!(!fixture.context.manager_runner.is_busy(managed_conv.id));

    let (server, cookie) = start_owner_test_server(&fixture.context).await?;
    let recover_body = serde_json::to_string(&RecoverManagerTurnRequest {
        mode: RecoverManagerTurnMode::Retry,
        target_block_id: user_block_id.as_i64(),
    })?;
    assert_conflict_json(
        server.addr,
        "POST",
        &format!(
            "/api/projects/proj-gaps-2/sessions/conversations/{}/recover",
            managed_conv.id.as_i64()
        ),
        &cookie,
        Some(&recover_body),
        "session_mutex_blocked",
    )
    .await?;

    let fork_body = serde_json::to_string(&ForkManagerContinuationRequest {
        kind: ForkManagerContinuationKind::Rerun {
            up_to_block_id: user_block_id.as_i64(),
        },
        harness: None,
        model: None,
        reasoning_effort: None,
    })?;
    assert_conflict_json(
        server.addr,
        "POST",
        &format!(
            "/api/projects/proj-gaps-2/sessions/conversations/{}/fork",
            managed_conv.id.as_i64()
        ),
        &cookie,
        Some(&fork_body),
        "session_mutex_blocked",
    )
    .await?;

    server.shutdown().await?;
    fixture.shutdown_context().await;
    Ok(())
}
