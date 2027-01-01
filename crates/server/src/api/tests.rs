// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use beamshift_confined_fs::resolve_or_keep;
use beamshift_contracts::{
    CreateProjectRequest, HarnessId, InvalidHarnessId, OpenScratchTabRequest, OpenTabRequest,
    ProjectSourceKindWire, UpdateProjectRequest,
};
use beamshift_core::access::AccessStore;
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::ledger::{ConversationKind, LedgerStore};
use beamshift_core::manager_session::{ManagerSessionStore, VmId, VmIdError};
use beamshift_core::mcp_auth::McpTabScope;
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::terminal::TabId;
use beamshift_core::worktree::{NewProjectWorktree, WorktreeId, WorktreeStore};
use beamshift_daemon_protocol::client::{DaemonClient, DaemonClientError};
use beamshift_daemon_protocol::frame::{FrameReader, FrameWriter};
use beamshift_daemon_protocol::protocol::{
    ClientHello, DaemonCapability, DaemonErrorWire, RpcRequest, RpcResponse, TabKindWire,
    TabMetaWire, TabOwnerWire, TabStateWire, VmToolchainWire,
};
use beamshift_daemon_protocol::run_dir::RunDirectory;
use beamshift_harness::HarnessLayerError;
use beamshift_isolated_vm::VmToolchain;
use beamshift_ledger::reactive;
use beamshift_store::{SqliteStore, StoreError};
use beamshift_voice::VoiceRuntime;
use tokio::net::UnixListener;
use tokio::sync::{Mutex, Notify, mpsc, watch};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use super::{
    ApiError, DeleteProjectQuery, VmCatalogQuery, create_init_git_project_with_id_blocking,
    create_project, delete_project, list_projects, list_vms, open_scratch_tab, open_tab,
    persist_managed_project, persist_managed_project_with_worktree_id, stop_vm, update_project,
};

fn create_init_git_project_blocking(
    scratch_cleanup: &ScratchCleanup,
    data_dir: &Path,
    valid_name: String,
    default_branch: Option<&str>,
) -> Result<beamshift_core::project::Project, ApiError> {
    create_init_git_project_with_id_blocking(
        scratch_cleanup,
        data_dir,
        ProjectId::new(Uuid::new_v4().to_string()),
        valid_name,
        default_branch,
    )
}
use crate::agentd_bridge::{AgentdBridgeError, AgentdBroker};
use crate::board_attachments::BoardAttachmentStore;
use crate::bus::ChangeHub;
use crate::clipboard::ClipboardBroker;
use crate::dashboard::DashboardHub;
use crate::favicon_api::FaviconInitError;
use crate::file_share::FileShareBroker;
use crate::git_repos::{self, GitRepoError};
use crate::guest_credentials::{GuestCredentials, GuestCredentialsError};
use crate::harness_policy::test_support::test_harness_policy;
use crate::local_attachments::{LocalAttachmentError, LocalAttachmentStore};
use crate::manager_attachments::{ManagerAttachmentOpenError, ManagerAttachmentStore};
use crate::manager_runner::{ManagerRunner, ManagerRunnerConfig};
use crate::manager_vm::test_support::{insert_evicting_vm, insert_tracked_vm_with_id};
use crate::manager_vm::{ManagerVmPool, ManagerVmPoolConfig};
use crate::mcp_auth::{McpAuthError, McpTokenBroker, load_or_create_signing_key};
use crate::opening_tabs::OpeningTabs;
use crate::routes::ServerContext;
use crate::scratch_cleanup::ScratchCleanup;
use crate::subagent_manager::{SubagentManager, SubagentManagerConfig};
use crate::title_generator::{AgentdTitleDeriver, TitleGenerator, TitleGeneratorConfig};
use crate::vm_files::VmFileBroker;

#[derive(Debug)]
pub(crate) enum ApiTestError {
    Io(io::Error),
    Store(StoreError),
    Git(GitRepoError),
    Daemon(DaemonClientError),
    Favicon(FaviconInitError),
    Harness(HarnessLayerError),
    Credentials(GuestCredentialsError),
    McpAuth(McpAuthError),
    Agentd(AgentdBridgeError),
    LocalAttachments(LocalAttachmentError),
    StagedAttachments(ManagerAttachmentOpenError),
    InvalidHarnessId(InvalidHarnessId),
    VmId(VmIdError),
    Api(ApiError),
    GitCommandFailed { stderr: String },
}

impl fmt::Display for ApiTestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(formatter),
            Self::Store(err) => err.fmt(formatter),
            Self::Git(err) => err.fmt(formatter),
            Self::Daemon(err) => err.fmt(formatter),
            Self::Favicon(err) => err.fmt(formatter),
            Self::Harness(err) => err.fmt(formatter),
            Self::Credentials(err) => err.fmt(formatter),
            Self::McpAuth(err) => err.fmt(formatter),
            Self::Agentd(err) => err.fmt(formatter),
            Self::LocalAttachments(err) => err.fmt(formatter),
            Self::StagedAttachments(err) => err.fmt(formatter),
            Self::InvalidHarnessId(err) => err.fmt(formatter),
            Self::VmId(err) => err.fmt(formatter),
            Self::Api(err) => write!(
                formatter,
                "{}: {} ({})",
                err.status_code(),
                err.error_code(),
                err.message()
            ),
            Self::GitCommandFailed { stderr } => formatter.write_str(stderr),
        }
    }
}

impl Error for ApiTestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Store(err) => Some(err),
            Self::Git(err) => Some(err),
            Self::Daemon(err) => Some(err),
            Self::Favicon(err) => Some(err),
            Self::Harness(err) => Some(err),
            Self::Credentials(err) => Some(err),
            Self::McpAuth(err) => Some(err),
            Self::Agentd(err) => Some(err),
            Self::LocalAttachments(err) => Some(err),
            Self::StagedAttachments(err) => Some(err),
            Self::InvalidHarnessId(err) => Some(err),
            Self::VmId(err) => Some(err),
            Self::Api(_) | Self::GitCommandFailed { .. } => None,
        }
    }
}

impl From<io::Error> for ApiTestError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<StoreError> for ApiTestError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

impl From<GitRepoError> for ApiTestError {
    fn from(err: GitRepoError) -> Self {
        Self::Git(err)
    }
}

impl From<DaemonClientError> for ApiTestError {
    fn from(err: DaemonClientError) -> Self {
        Self::Daemon(err)
    }
}

impl From<FaviconInitError> for ApiTestError {
    fn from(err: FaviconInitError) -> Self {
        Self::Favicon(err)
    }
}

impl From<HarnessLayerError> for ApiTestError {
    fn from(err: HarnessLayerError) -> Self {
        Self::Harness(err)
    }
}

impl From<GuestCredentialsError> for ApiTestError {
    fn from(err: GuestCredentialsError) -> Self {
        Self::Credentials(err)
    }
}

impl From<McpAuthError> for ApiTestError {
    fn from(err: McpAuthError) -> Self {
        Self::McpAuth(err)
    }
}

impl From<AgentdBridgeError> for ApiTestError {
    fn from(err: AgentdBridgeError) -> Self {
        Self::Agentd(err)
    }
}

impl From<LocalAttachmentError> for ApiTestError {
    fn from(err: LocalAttachmentError) -> Self {
        Self::LocalAttachments(err)
    }
}

impl From<ManagerAttachmentOpenError> for ApiTestError {
    fn from(err: ManagerAttachmentOpenError) -> Self {
        Self::StagedAttachments(err)
    }
}

impl From<InvalidHarnessId> for ApiTestError {
    fn from(err: InvalidHarnessId) -> Self {
        Self::InvalidHarnessId(err)
    }
}

impl From<VmIdError> for ApiTestError {
    fn from(err: VmIdError) -> Self {
        Self::VmId(err)
    }
}

impl From<ApiError> for ApiTestError {
    fn from(err: ApiError) -> Self {
        Self::Api(err)
    }
}

pub(crate) struct TempDir {
    pub(crate) path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Result<Self, io::Error> {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.path) {
            eprintln!("failed to clean up temp dir {}: {err}", self.path.display());
        }
    }
}

fn run_git_ok(args: &[&str]) -> Result<(), ApiTestError> {
    let output = Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(ApiTestError::GitCommandFailed {
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }
    Ok(())
}

#[test]
fn from_daemon_maps_unknown_error_to_internal_server_error() {
    let err = DaemonClientError::Daemon(DaemonErrorWire::Unknown {
        variant: String::from("FutureFailure"),
    });
    let api_error = ApiError::from_daemon(&err);
    assert_eq!(api_error.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(api_error.code, "internal_error");
}

#[test]
fn from_daemon_maps_unsupported_error_to_service_unavailable() {
    let err = DaemonClientError::Daemon(DaemonErrorWire::Unsupported {
        operation: String::from("FutureRpc"),
    });
    let api_error = ApiError::from_daemon(&err);
    assert_eq!(api_error.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(api_error.code, "daemon_operation_unsupported");
}

#[test]
fn init_git_project_creates_primary_default_branch_worktree() -> Result<(), ApiTestError> {
    let dir = TempDir::new("beamshift-api-init-git")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let cleanup = ScratchCleanup::new(Arc::clone(&store));

    let project = create_init_git_project_blocking(
        &cleanup,
        &dir.path,
        String::from("Ledger"),
        Some("develop"),
    )?;
    let worktrees = store.list_worktrees(&project.id)?;
    assert_eq!(worktrees.len(), 1);
    let primary = &worktrees[0];
    assert!(primary.is_primary);
    assert_eq!(primary.name, "develop");
    assert_eq!(primary.branch.as_deref(), Some("develop"));
    assert!(Path::new(&primary.path).is_dir());

    let state = git_repos::inspect_worktree(
        Path::new(&project.root_path),
        &primary.id,
        Path::new(&primary.path),
    );
    assert_eq!(state.current_branch.as_deref(), Some("develop"));
    assert!(!state.dirty);
    assert_eq!(
        store.get_primary_worktree(&project.id)?,
        Some(primary.clone())
    );
    Ok(())
}

#[test]
fn persist_managed_project_supports_cloned_empty_remote_and_rolls_back_on_failure()
-> Result<(), ApiTestError> {
    let dir = TempDir::new("beamshift-api-clone-rollback")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let cleanup = ScratchCleanup::new(Arc::clone(&store));

    let empty_remote = dir.path.join("empty-remote.git");
    let empty_remote_str = empty_remote.to_string_lossy().into_owned();
    run_git_ok(&[
        "init",
        "--bare",
        "--initial-branch=trunk",
        &empty_remote_str,
    ])?;

    let cloned_id = ProjectId::new("proj-empty-clone");
    let bare_path = dir.path.join("repos").join("proj-empty-clone.git");
    fs::create_dir_all(dir.path.join("repos"))?;
    let bare_path_str = bare_path.to_string_lossy().into_owned();
    run_git_ok(&["clone", "--bare", &empty_remote_str, &bare_path_str])?;

    let branch = git_repos::read_default_branch(&bare_path)?;
    assert_eq!(branch, "trunk");
    let input = NewProject {
        id: cloned_id.clone(),
        name: String::from("Empty Clone"),
        root_path: git_repos::path_to_utf8(&bare_path)?,
        source_kind: ProjectSourceKind::ManagedGit,
        remote_url: Some(String::from("https://example.invalid/org/empty.git")),
    };
    let created = persist_managed_project(&cleanup, &dir.path, &input, &branch)?;
    let primary = store.get_primary_worktree(&created.id)?;
    assert!(primary.as_ref().is_some_and(|wt| {
        wt.is_primary && wt.branch.as_deref() == Some("trunk") && Path::new(&wt.path).is_dir()
    }));

    let fail_id = ProjectId::new("proj-rollback");
    let fail_bare = git_repos::init_bare_repo(&dir.path, &fail_id, "main")?;
    let collide_wt_id = WorktreeId::new("wt-collide");
    let colliding_path = git_repos::path_to_utf8(&resolve_or_keep(
        dir.path
            .join("worktrees")
            .join(fail_id.as_str())
            .join(collide_wt_id.as_str()),
    ))?;
    let blocker = store.create_worktree(&NewProjectWorktree {
        id: WorktreeId::new("wt-blocker"),
        project_id: created.id.clone(),
        name: String::from("blocker"),
        branch: Some(String::from("blocker")),
        path: colliding_path,
        is_primary: false,
    })?;
    assert!(!blocker.is_primary);

    let fail_input = NewProject {
        id: fail_id.clone(),
        name: String::from("Rollback"),
        root_path: git_repos::path_to_utf8(&fail_bare)?,
        source_kind: ProjectSourceKind::ManagedGit,
        remote_url: None,
    };
    let failure = persist_managed_project_with_worktree_id(
        &cleanup,
        &dir.path,
        &fail_input,
        collide_wt_id,
        "main",
    );
    assert!(matches!(
        failure,
        Err(ref err)
            if err.status_code() == StatusCode::CONFLICT
                && err.error_code() == "duplicate_worktree_path"
    ));
    assert_eq!(store.get_project(&fail_id)?, None);
    assert!(store.list_worktrees(&fail_id)?.is_empty());
    assert!(!fail_bare.exists());
    assert!(!dir.path.join("worktrees").join(fail_id.as_str()).exists());
    Ok(())
}

pub(crate) async fn connect_ping_only_daemon(
    data_dir: &Path,
    shutdown: CancellationToken,
) -> Result<(DaemonClient, tokio::task::JoinHandle<()>), ApiTestError> {
    let run_dir = RunDirectory::new(data_dir);
    let socket_path = run_dir.socket_path();
    if let Some(parent) = socket_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let listener = UnixListener::bind(&socket_path)?;
    let server_task = tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                () = shutdown.cancelled() => break,
                res = listener.accept() => res,
            };
            let Ok((mut stream, _)) = accepted else {
                break;
            };
            let (read_half, write_half) = stream.split();
            let mut reader = FrameReader::new(read_half);
            let mut writer = FrameWriter::new(write_half);
            let response = match reader.read::<ClientHello>().await {
                Ok(Some(ClientHello::Rpc(RpcRequest::Ping))) => Some(RpcResponse::Pong {
                    protocol_version: Some(beamshift_contracts::PROTOCOL_VERSION),
                    daemon_pid: std::process::id(),
                    capabilities: Some(vec![DaemonCapability::Tabs, DaemonCapability::StopVm]),
                    build_hash: Some(beamshift_server::build_info::DAEMON_BUILD_HASH.to_owned()),
                }),
                Ok(Some(ClientHello::Rpc(RpcRequest::ListTabs { .. }))) => {
                    Some(RpcResponse::Tabs(Vec::new()))
                }
                Ok(Some(ClientHello::Rpc(RpcRequest::GetTab { .. }))) => {
                    Some(RpcResponse::Tab(None))
                }
                Ok(Some(ClientHello::Rpc(RpcRequest::StopVm { .. }))) => Some(RpcResponse::Unit),
                _ => None,
            };
            if let Some(resp) = response
                && let Err(err) = writer.write(&resp).await
            {
                eprintln!("fake daemon rpc write failed: {err}");
            }
        }
    });
    let client = DaemonClient::connect_or_spawn(
        data_dir.to_path_buf(),
        PathBuf::from("/nonexistent/beamshift-daemon"),
        VmToolchainWire {
            agentic_vm_flake: None,
            vm_flake_attr: None,
            launcher_bin: None,
            attach_bin: None,
            manager_bin: None,
            nix_bin: PathBuf::from("nix"),
        },
    )
    .await?;
    Ok((client, server_task))
}

async fn watch_tabs_signal(
    defer_signal: &beamshift_ledger::reactivity::DeferSignal,
    tabs_tx: &mpsc::UnboundedSender<()>,
) {
    reactive! {
        defer_signal.react();
        if tabs_tx.send(()).is_err() {
            eprintln!("tabs test receiver dropped");
        }
    }
}

struct ManagerTestStack {
    manager_vms: Arc<ManagerVmPool>,
    manager_runner: Arc<ManagerRunner>,
    subagents: Arc<SubagentManager>,
    schedule_notify: Arc<Notify>,
    board_notify: Arc<Notify>,
    mem_tx: watch::Sender<Option<crate::dashboard::HostMemorySample>>,
    wake_rx: mpsc::UnboundedReceiver<beamshift_core::ledger::ConversationId>,
}

fn build_manager_test_stack(
    data_dir: &Path,
    store: &Arc<SqliteStore>,
    harnesses: &Arc<crate::harness_policy::HarnessPolicy>,
    bus: &Arc<ChangeHub>,
    agentd: &Arc<AgentdBroker>,
    mcp_auth: &Arc<McpTokenBroker>,
    shutdown: &CancellationToken,
) -> ManagerTestStack {
    let (mem_tx, mem_rx) = watch::channel(None);
    let manager_vms = Arc::new(ManagerVmPool::new(ManagerVmPoolConfig {
        data_dir: data_dir.to_path_buf(),
        toolchain: VmToolchain::with_default_nix(),
        store: Arc::clone(store),
        harnesses: Arc::clone(harnesses),
        bus: Arc::clone(bus),
        agentd: Arc::clone(agentd),
        mcp_auth: Arc::clone(mcp_auth),
        memory_samples: mem_rx,
        shutdown: shutdown.clone(),
    }));
    let schedule_notify = Arc::new(Notify::new());
    let board_notify = Arc::new(Notify::new());
    let (manager_runner, wake_rx) = ManagerRunner::new(ManagerRunnerConfig {
        store: Arc::clone(store),
        harnesses: Arc::clone(harnesses),
        bus: Arc::clone(bus),
        agentd: Arc::clone(agentd),
        manager_vms: Arc::clone(&manager_vms),
        schedule_notify: Arc::clone(&schedule_notify),
        board_notify: Arc::clone(&board_notify),
        shutdown: shutdown.clone(),
    });
    let subagents = SubagentManager::new(SubagentManagerConfig {
        store: Arc::clone(store),
        harnesses: Arc::clone(harnesses),
        bus: Arc::clone(bus),
        agentd: Arc::clone(agentd),
        mcp_auth: Arc::clone(mcp_auth),
        manager_vms: Arc::clone(&manager_vms),
        manager_runner: Arc::clone(&manager_runner),
        shutdown: shutdown.clone(),
    });
    ManagerTestStack {
        manager_vms,
        manager_runner,
        subagents,
        schedule_notify,
        board_notify,
        mem_tx,
        wake_rx,
    }
}

pub(crate) struct StopVmRouteFixture {
    pub(crate) dir: TempDir,
    pub(crate) context: Arc<ServerContext>,
    mem_tx: watch::Sender<Option<crate::dashboard::HostMemorySample>>,
    wake_rx: mpsc::UnboundedReceiver<beamshift_core::ledger::ConversationId>,
    daemon_task: tokio::task::JoinHandle<()>,
}

fn build_test_title_generator(
    store: &Arc<SqliteStore>,
    harnesses: &Arc<crate::harness_policy::HarnessPolicy>,
    bus: &Arc<ChangeHub>,
    agentd: &Arc<AgentdBroker>,
    manager: &ManagerTestStack,
    shutdown: &CancellationToken,
) -> Arc<TitleGenerator> {
    TitleGenerator::new(TitleGeneratorConfig {
        store: Arc::clone(store),
        harnesses: Arc::clone(harnesses),
        bus: Arc::clone(bus),
        deriver: Arc::new(AgentdTitleDeriver::new(
            Arc::clone(store),
            Arc::clone(agentd),
            Arc::clone(&manager.manager_vms),
            Arc::clone(&manager.manager_runner),
        )),
        shutdown: shutdown.clone(),
    })
}

impl StopVmRouteFixture {
    pub(crate) async fn new(
        prefix: &str,
    ) -> Result<(Self, beamshift_ledger::reactivity::DeferSignal), ApiTestError> {
        let harnesses = test_harness_policy()?;
        Self::new_with_harnesses(prefix, harnesses).await
    }

    pub(crate) async fn new_with_harnesses(
        prefix: &str,
        harnesses: Arc<crate::harness_policy::HarnessPolicy>,
    ) -> Result<(Self, beamshift_ledger::reactivity::DeferSignal), ApiTestError> {
        Self::new_with_builder(prefix, harnesses, |data_dir, shutdown| async move {
            connect_ping_only_daemon(&data_dir, shutdown).await
        })
        .await
    }

    pub(crate) async fn new_with_daemon<F, Fut>(
        prefix: &str,
        connect_daemon: F,
    ) -> Result<(Self, beamshift_ledger::reactivity::DeferSignal), ApiTestError>
    where
        F: FnOnce(PathBuf, CancellationToken) -> Fut,
        Fut: std::future::Future<
                Output = Result<(DaemonClient, tokio::task::JoinHandle<()>), ApiTestError>,
            >,
    {
        let harnesses = test_harness_policy()?;
        Self::new_with_builder(prefix, harnesses, connect_daemon).await
    }

    async fn new_with_builder<F, Fut>(
        prefix: &str,
        harnesses: Arc<crate::harness_policy::HarnessPolicy>,
        connect_daemon: F,
    ) -> Result<(Self, beamshift_ledger::reactivity::DeferSignal), ApiTestError>
    where
        F: FnOnce(PathBuf, CancellationToken) -> Fut,
        Fut: std::future::Future<
                Output = Result<(DaemonClient, tokio::task::JoinHandle<()>), ApiTestError>,
            >,
    {
        let dir = TempDir::new(prefix)?;
        let store = Arc::new(SqliteStore::open(&dir.path)?);
        let shutdown = CancellationToken::new();
        let (daemon, daemon_task) = connect_daemon(dir.path.clone(), shutdown.clone()).await?;
        let (bus, defer_signal) = ChangeHub::new();
        let bus = Arc::new(bus);
        let guest_credentials =
            Arc::new(GuestCredentials::start(dir.path.join("guest-credentials")).await?);
        let cred_handle = guest_credentials.handle();
        let clipboard = Arc::new(ClipboardBroker::new(
            String::from("http://127.0.0.1:0/clipboard"),
            cred_handle.clone(),
        ));
        let signing_key = load_or_create_signing_key(&dir.path)?;
        let mcp_auth = Arc::new(
            McpTokenBroker::new(
                String::from("http://127.0.0.1:0/mcp"),
                signing_key,
                cred_handle.clone(),
            )
            .with_store(Arc::clone(&store)),
        );
        let agentd = Arc::new(AgentdBroker::new(
            String::from("ws://127.0.0.1:0/agentd"),
            cred_handle,
        ));
        let manager = build_manager_test_stack(
            &dir.path, &store, &harnesses, &bus, &agentd, &mcp_auth, &shutdown,
        );
        let title_generator =
            build_test_title_generator(&store, &harnesses, &bus, &agentd, &manager, &shutdown);
        let change_bus = Arc::clone(&bus) as Arc<dyn beamshift_core::change::ChangeBus>;
        let host_tls = Arc::new(crate::tls::TailscaleTlsState::new(Arc::clone(&change_bus)));
        let git_prompts = Arc::new(crate::git_prompt::GitPromptBroker::new(
            dir.path.clone(),
            change_bus,
        ));
        let daemon = Arc::new(daemon);
        let component_rollouts = Arc::new(
            beamshift_server::component_rollout::ComponentRolloutCoordinator::for_daemon(
                Arc::clone(&daemon),
                beamshift_server::build_info::DAEMON_BUILD_HASH,
            ),
        );
        let context = Arc::new(ServerContext {
            data_dir: dir.path.clone(),
            store: Arc::clone(&store),
            harnesses,
            daemon,
            component_rollouts,
            vm_attach_lock: Arc::new(Mutex::new(())),
            project_lifecycle_lock: Arc::new(Mutex::new(())),
            git_sync_locks: Arc::new(crate::session_git::SessionGitSyncLocks::default()),
            git_prompts,
            host_command_conclusions: Arc::new(Mutex::new(())),
            host_command_tasks: TaskTracker::new(),
            scratch_cleanup: Arc::new(ScratchCleanup::new(Arc::clone(&store))),
            bus,
            schedule_notify: manager.schedule_notify,
            board_notify: manager.board_notify,
            guest_credentials,
            clipboard,
            mcp_auth,
            agentd,
            manager_vms: manager.manager_vms,
            manager_runner: manager.manager_runner,
            subagents: manager.subagents,
            title_generator,
            vm_files: Arc::new(VmFileBroker::new()),
            file_shares: Arc::new(FileShareBroker::new()),
            dashboard: Arc::new(DashboardHub::new()),
            local_attachments: Arc::new(LocalAttachmentStore::open(dir.path.join("uploads"))?),
            manager_attachments: Arc::new(ManagerAttachmentStore::open_under_data_dir(&dir.path)?),
            board_attachments: Arc::new(BoardAttachmentStore::open_under_data_dir(&dir.path)?),
            opening_tabs: Arc::new(OpeningTabs::default()),
            voice: Arc::new(VoiceRuntime::new(&dir.path)),
            session_sockets: Arc::new(crate::session_sockets::ActiveSessionSockets::new()),
            fonts: crate::assets::FontAssetCache::new(None),
            draft_renderer: crate::mcp_tools::test_draft_renderer(&dir.path),
            favicon_cache: Arc::new(crate::favicon_api::FaviconCache::new()?),
            host_tls,
            tls_enabled: false,
            boot_id: Uuid::new_v4().to_string(),
            handoff_notice: CancellationToken::new(),
            shutdown,
        });
        Ok((
            Self {
                dir,
                context,
                mem_tx: manager.mem_tx,
                wake_rx: manager.wake_rx,
                daemon_task,
            },
            defer_signal,
        ))
    }

    async fn shutdown(self, tabs_task: tokio::task::JoinHandle<()>) {
        self.shutdown_inner(Some(tabs_task)).await;
    }

    pub(crate) async fn shutdown_context(self) {
        self.shutdown_inner(None).await;
    }

    async fn shutdown_inner(self, tabs_task: Option<tokio::task::JoinHandle<()>>) {
        let guest_credentials = Arc::clone(&self.context.guest_credentials);
        self.context.shutdown.cancel();
        drop(self.mem_tx);
        drop(self.wake_rx);
        drop(self.context);
        if let Some(task) = tabs_task
            && let Err(err) = task.await
        {
            eprintln!("tabs watcher task join failed: {err}");
        }
        if let Err(err) = self.daemon_task.await {
            eprintln!("fake daemon task join failed: {err}");
        }
        if let Ok(creds) = Arc::try_unwrap(guest_credentials) {
            creds.shutdown().await;
        }
    }
}

#[tokio::test]
async fn stop_vm_route_evicts_manager_vm_revokes_credentials_and_publishes_topics()
-> Result<(), ApiTestError> {
    let (fixture, defer_signal) = StopVmRouteFixture::new("beamshift-api-stop-vm").await?;
    let project_id = ProjectId::new("proj-stop-vm-route");
    let project_root = fixture.dir.path.join("project-root");
    fs::create_dir_all(&project_root)?;
    let created = fixture.context.store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("Stop VM Route"),
        root_path: project_root.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(created.id, project_id);

    let conv = fixture.context.store.create_conversation(&project_id)?;
    let vm_id = VmId::parse("vm-route-stop-42")?;
    insert_tracked_vm_with_id(&fixture.context.manager_vms, conv.id, vm_id.clone(), false).await;

    let tab_id = TabId::new("tab-route-stop-42");
    let mcp_file = fixture
        .context
        .mcp_auth
        .provision_tab(
            &tab_id,
            &project_id,
            McpTabScope::ManualSession,
            String::from("test-session"),
            None,
        )
        .await?;
    fixture
        .context
        .mcp_auth
        .bind_vm(&tab_id, vm_id.as_str())
        .await;
    let agentd_file = fixture.context.agentd.provision_vm(vm_id.as_str()).await?;
    assert!(mcp_file.exists());
    assert!(fixture.context.mcp_auth.has_vm_session(vm_id.as_str()));
    assert!(agentd_file.exists());

    let (mut ledger_rx, attach_outcome) = fixture.context.bus.attach(None);
    assert!(matches!(
        attach_outcome,
        beamshift_ledger::bus::AttachOutcome::Replayed { .. }
    ));
    let (tabs_tx, mut tabs_rx) = mpsc::unbounded_channel();
    let tabs_shutdown = fixture.context.shutdown.clone();
    let tabs_task = tokio::spawn(async move {
        tokio::select! {
            () = tabs_shutdown.cancelled() => {}
            () = watch_tabs_signal(&defer_signal, &tabs_tx) => {}
        }
    });
    assert_eq!(tabs_rx.recv().await, Some(()));

    let owner = crate::auth_test_support::owner_session(&fixture.context.store)?;
    let (status, body) = stop_vm(
        owner,
        State(Arc::clone(&fixture.context)),
        AxumPath(vm_id.as_str().to_owned()),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(body.0.deleted_scratch.is_none());
    assert_eq!(fixture.context.manager_vms.owning_vm(conv.id).await, None);
    assert!(
        fixture
            .context
            .store
            .get_manager_session(conv.id)?
            .and_then(|record| record.vm_id)
            .is_none()
    );
    assert!(!fixture.context.mcp_auth.has_vm_session(vm_id.as_str()));
    assert!(!mcp_file.exists());
    assert!(!agentd_file.exists());

    let mut seen_ledger = false;
    let mut seen_scoped_tabs = false;
    while let Ok(envelope) = ledger_rx.try_recv() {
        if envelope.event.topic == ChangeTopic::Ledger {
            seen_ledger = true;
        }
        if envelope.event == ChangeSignal::for_project(ChangeTopic::Tabs, project_id.clone()) {
            seen_scoped_tabs = true;
        }
    }
    assert!(seen_ledger);
    assert!(seen_scoped_tabs);
    assert!(tabs_rx.try_recv().is_err());

    fixture.shutdown(tabs_task).await;
    Ok(())
}

fn create_local_project_fixture(
    fixture: &StopVmRouteFixture,
    id: &str,
    name: &str,
    dir_name: &str,
) -> Result<(ProjectId, PathBuf), ApiTestError> {
    let project_id = ProjectId::new(id);
    let root = fixture.dir.path.join(dir_name);
    fs::create_dir_all(&root)?;
    let created = fixture.context.store.create_project(&NewProject {
        id: project_id.clone(),
        name: name.to_owned(),
        root_path: root.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(created.id, project_id);
    Ok((project_id, root))
}

fn sample_running_vm_record(
    id: &str,
    project_path: &Path,
    entrypoint: &str,
    uptime_secs: u64,
) -> crate::vms::RunningVmRecord {
    crate::vms::RunningVmRecord {
        id: id.to_owned(),
        pid: Some(4242),
        launcher: Some(String::from("beamshift-agentic-vm")),
        entrypoint: Some(entrypoint.to_owned()),
        project_path: Some(project_path.to_string_lossy().into_owned()),
        vm_dir: None,
        file_server: None,
        voidport_namespace: None,
        voidport_control: None,
        uptime_secs: Some(uptime_secs),
        scratch: None,
    }
}

#[tokio::test]
async fn list_vms_excludes_manager_pool_and_workspace_vms() -> Result<(), ApiTestError> {
    let (fixture, defer_signal) = StopVmRouteFixture::new("beamshift-api-list-vms").await?;
    drop(defer_signal);
    let (project_id, project_root) = create_local_project_fixture(
        &fixture,
        "proj-list-vms",
        "List VMs Project",
        "project-root",
    )?;

    let coding_conv = fixture.context.store.create_conversation_for_kind(
        &project_id,
        ConversationKind::Coding,
        None,
    )?;
    let manager_conv = fixture.context.store.create_conversation(&project_id)?;
    let evicting_conv = fixture.context.store.create_conversation_for_kind(
        &project_id,
        ConversationKind::Coding,
        None,
    )?;

    let owned_in_mem = VmId::parse("vm-headless-in-mem")?;
    insert_tracked_vm_with_id(
        &fixture.context.manager_vms,
        coding_conv.id,
        owned_in_mem.clone(),
        false,
    )
    .await;

    let owned_persisted = VmId::parse("vm-pm-persisted")?;
    let harness = HarnessId::parse("codex")?;
    let persisted_session = fixture.context.store.upsert_manager_session(
        manager_conv.id,
        &harness,
        None,
        Some(&owned_persisted),
    )?;
    assert_eq!(
        persisted_session.vm_id.as_ref().map(VmId::as_str),
        Some(owned_persisted.as_str())
    );

    let owned_evicting = VmId::parse("vm-headless-evicting")?;
    insert_evicting_vm(
        &fixture.context.manager_vms,
        evicting_conv.id,
        owned_evicting.clone(),
    )
    .await;

    let owned_ids = fixture.context.manager_vms.owned_vm_ids().await;
    assert!(owned_ids.contains(owned_in_mem.as_str()));
    assert!(owned_ids.contains(owned_persisted.as_str()));
    assert!(owned_ids.contains(owned_evicting.as_str()));

    let workspaces_root = fixture.context.manager_vms.workspaces_root();
    let booting_workspace = workspaces_root.join("conv-99");
    fs::create_dir_all(&booting_workspace)?;

    let mut running = vec![
        sample_running_vm_record(owned_in_mem.as_str(), &project_root, "codex", 12),
        sample_running_vm_record(owned_persisted.as_str(), &project_root, "codex", 20),
        sample_running_vm_record(owned_evicting.as_str(), &project_root, "codex", 18),
        sample_running_vm_record(
            "vm-headless-entrypoint",
            &project_root,
            "beamshift-agentd",
            7,
        ),
        sample_running_vm_record(
            "vm-booting-workspace",
            &booting_workspace,
            "beamshift-agentic-vm",
            3,
        ),
        sample_running_vm_record("vm-terminal-detached", &project_root, "claude", 45),
    ];

    crate::vms::exclude_managed_vm_records(&mut running, &owned_ids, &workspaces_root);
    assert_eq!(running.len(), 1);
    assert_eq!(running[0].id, "vm-terminal-detached");

    let owner = crate::auth_test_support::owner_session(&fixture.context.store)?;
    let catalog = list_vms(
        owner,
        State(Arc::clone(&fixture.context)),
        Query(VmCatalogQuery { project_id: None }),
    )
    .await?
    .0;
    assert!(
        catalog
            .running
            .iter()
            .all(|vm| !owned_ids.contains(&vm.id) && !vm.is_headless_entrypoint())
    );

    fixture.shutdown_context().await;
    Ok(())
}

async fn assert_project_attach_error(
    fixture: &StopVmRouteFixture,
    project_id: &ProjectId,
    vm_id: &VmId,
    expected_status: StatusCode,
    expected_code: &str,
) -> Result<(), ApiTestError> {
    let owner = crate::auth_test_support::owner_session(&fixture.context.store)?;
    let result = open_tab(
        owner,
        State(Arc::clone(&fixture.context)),
        AxumPath(project_id.as_str().to_owned()),
        Json(OpenTabRequest::Attach {
            vm_id: vm_id.as_str().to_owned(),
            cols: 120,
            rows: 34,
        }),
    )
    .await;
    assert!(matches!(
        result,
        Err(ref err)
            if err.status_code() == expected_status && err.error_code() == expected_code
    ));
    Ok(())
}

async fn assert_scratch_attach_error(
    fixture: &StopVmRouteFixture,
    vm_id: &VmId,
    expected_status: StatusCode,
    expected_code: &str,
) -> Result<(), ApiTestError> {
    let owner = crate::auth_test_support::owner_session(&fixture.context.store)?;
    let result = open_scratch_tab(
        owner,
        State(Arc::clone(&fixture.context)),
        Json(OpenScratchTabRequest::Attach {
            vm_id: vm_id.as_str().to_owned(),
            cols: 120,
            rows: 34,
        }),
    )
    .await;
    assert!(matches!(
        result,
        Err(ref err)
            if err.status_code() == expected_status && err.error_code() == expected_code
    ));
    Ok(())
}

#[tokio::test]
async fn open_tab_attach_rejects_headless_managed_vms_defensively() -> Result<(), ApiTestError> {
    let (fixture, defer_signal) = StopVmRouteFixture::new("beamshift-api-reject-attach").await?;
    drop(defer_signal);

    let (primary_project, _) =
        create_local_project_fixture(&fixture, "proj-attach-primary", "Primary", "primary")?;
    let (secondary_project, _) =
        create_local_project_fixture(&fixture, "proj-attach-other", "Secondary", "secondary")?;

    let active_coding = fixture.context.store.create_conversation_for_kind(
        &primary_project,
        ConversationKind::Coding,
        None,
    )?;
    let evicting_coding = fixture.context.store.create_conversation_for_kind(
        &primary_project,
        ConversationKind::Coding,
        None,
    )?;
    let manager_conv = fixture
        .context
        .store
        .create_conversation(&primary_project)?;
    let other_coding = fixture.context.store.create_conversation_for_kind(
        &secondary_project,
        ConversationKind::Coding,
        None,
    )?;
    let scratch_dir = fixture.dir.path.join("scratch-headless");
    fs::create_dir_all(&scratch_dir)?;
    let (scratch_conv, _) = fixture.context.store.create_scratch_conversation(
        "scratch-headless-1",
        &scratch_dir.to_string_lossy(),
        &[],
    )?;

    let active_vm = VmId::parse("vm-attach-reject-active")?;
    let evicting_vm = VmId::parse("vm-attach-reject-evicting")?;
    let manager_vm = VmId::parse("vm-attach-reject-manager")?;
    let other_vm = VmId::parse("vm-attach-reject-other")?;
    let scratch_vm = VmId::parse("vm-attach-reject-scratch")?;

    insert_tracked_vm_with_id(
        &fixture.context.manager_vms,
        active_coding.id,
        active_vm.clone(),
        true,
    )
    .await;
    insert_evicting_vm(
        &fixture.context.manager_vms,
        evicting_coding.id,
        evicting_vm.clone(),
    )
    .await;
    insert_tracked_vm_with_id(
        &fixture.context.manager_vms,
        manager_conv.id,
        manager_vm.clone(),
        false,
    )
    .await;
    insert_tracked_vm_with_id(
        &fixture.context.manager_vms,
        other_coding.id,
        other_vm.clone(),
        false,
    )
    .await;
    insert_evicting_vm(
        &fixture.context.manager_vms,
        scratch_conv.id,
        scratch_vm.clone(),
    )
    .await;

    for target_vm in [&active_vm, &evicting_vm, &manager_vm] {
        assert_project_attach_error(
            &fixture,
            &primary_project,
            target_vm,
            StatusCode::CONFLICT,
            "headless_vm_not_attachable",
        )
        .await?;
    }
    assert_project_attach_error(
        &fixture,
        &primary_project,
        &other_vm,
        StatusCode::NOT_FOUND,
        "vm_not_found",
    )
    .await?;
    assert_scratch_attach_error(
        &fixture,
        &scratch_vm,
        StatusCode::CONFLICT,
        "headless_vm_not_attachable",
    )
    .await?;
    assert_scratch_attach_error(&fixture, &active_vm, StatusCode::NOT_FOUND, "vm_not_found")
        .await?;

    fixture.shutdown_context().await;
    Ok(())
}

async fn connect_recording_stop_vm_daemon(
    data_dir: &Path,
    shutdown: CancellationToken,
    tabs: Vec<TabMetaWire>,
    stopped_vms: Arc<Mutex<Vec<String>>>,
) -> Result<(DaemonClient, tokio::task::JoinHandle<()>), ApiTestError> {
    let run_dir = RunDirectory::new(data_dir);
    let socket_path = run_dir.socket_path();
    if let Some(parent) = socket_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let listener = UnixListener::bind(&socket_path)?;
    let server_task = tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                () = shutdown.cancelled() => break,
                res = listener.accept() => res,
            };
            let Ok((mut stream, _)) = accepted else {
                break;
            };
            let (read_half, write_half) = stream.split();
            let mut reader = FrameReader::new(read_half);
            let mut writer = FrameWriter::new(write_half);
            let response = match reader.read::<ClientHello>().await {
                Ok(Some(ClientHello::Rpc(RpcRequest::Ping))) => Some(RpcResponse::Pong {
                    protocol_version: Some(beamshift_contracts::PROTOCOL_VERSION),
                    daemon_pid: std::process::id(),
                    capabilities: Some(vec![DaemonCapability::Tabs, DaemonCapability::StopVm]),
                    build_hash: Some(beamshift_server::build_info::DAEMON_BUILD_HASH.to_owned()),
                }),
                Ok(Some(ClientHello::Rpc(RpcRequest::ListTabs { .. }))) => {
                    Some(RpcResponse::Tabs(tabs.clone()))
                }
                Ok(Some(ClientHello::Rpc(RpcRequest::StopVm { vm_id, .. }))) => {
                    stopped_vms.lock().await.push(vm_id);
                    Some(RpcResponse::Unit)
                }
                _ => None,
            };
            if let Some(resp) = response
                && let Err(err) = writer.write(&resp).await
            {
                eprintln!("fake daemon rpc write failed: {err}");
            }
        }
    });
    let client = DaemonClient::connect_or_spawn(
        data_dir.to_path_buf(),
        PathBuf::from("/nonexistent/beamshift-daemon"),
        VmToolchainWire {
            agentic_vm_flake: None,
            vm_flake_attr: None,
            launcher_bin: None,
            attach_bin: None,
            manager_bin: None,
            nix_bin: PathBuf::from("nix"),
        },
    )
    .await?;
    Ok((client, server_task))
}

#[tokio::test]
async fn stop_vm_falls_through_for_live_file_backed_headless_vm_with_deleted_conversation()
-> Result<(), ApiTestError> {
    let project_id = ProjectId::new("proj-orphan-stop");
    let vm_id = VmId::parse("vm-orphan-deleted-conv")?;
    let stopped_vms = Arc::new(Mutex::new(Vec::new()));
    let stopped_for_daemon = Arc::clone(&stopped_vms);
    let tab_for_daemon = TabMetaWire {
        id: String::from("tab-orphan-owner"),
        owner: TabOwnerWire::Project {
            project_id: project_id.as_str().to_owned(),
        },
        kind: TabKindWire::Vm,
        label: String::from("Orphan VM"),
        entrypoint: None,
        workdir: None,
        vm_id: Some(vm_id.as_str().to_owned()),
        title: None,
        created_at: 1,
        state: TabStateWire::Running,
    };

    let (fixture, defer_signal) = StopVmRouteFixture::new_with_daemon(
        "beamshift-api-stop-orphan",
        move |data_dir, shutdown| async move {
            connect_recording_stop_vm_daemon(
                &data_dir,
                shutdown,
                vec![tab_for_daemon],
                stopped_for_daemon,
            )
            .await
        },
    )
    .await?;
    drop(defer_signal);

    let (created_project_id, _) = create_local_project_fixture(
        &fixture,
        project_id.as_str(),
        "Orphan Stop Project",
        "project-root",
    )?;
    assert_eq!(created_project_id, project_id);

    let conv = fixture.context.store.create_conversation_for_kind(
        &project_id,
        ConversationKind::Coding,
        None,
    )?;
    let vm_ids_dir = fixture.dir.path.join("manager-vm-ids");
    fs::create_dir_all(&vm_ids_dir)?;
    let vm_id_file = vm_ids_dir.join(format!("conv-{}.vm-id", conv.id.as_i64()));
    fs::write(&vm_id_file, format!("{}\n", vm_id.as_str()))?;
    assert!(fixture.context.store.delete_conversation_by_kind(
        &project_id,
        ConversationKind::Coding,
        conv.id
    )?);
    assert_eq!(
        fixture
            .context
            .manager_vms
            .conversation_for_vm(vm_id.as_str())
            .await,
        Some(conv.id)
    );

    let read_only_role = fixture.context.store.create_role("read-only-no-stop")?;
    let denied_session =
        crate::auth_test_support::session_for_role(&fixture.context.store, read_only_role.id)?;
    let denied = stop_vm(
        denied_session,
        State(Arc::clone(&fixture.context)),
        AxumPath(vm_id.as_str().to_owned()),
    )
    .await;
    assert!(matches!(
        denied,
        Err(ref err)
            if err.status_code() == StatusCode::NOT_FOUND && err.error_code() == "vm_not_found"
    ));
    assert!(stopped_vms.lock().await.is_empty());

    let agentd_file = fixture.context.agentd.provision_vm(vm_id.as_str()).await?;
    assert!(agentd_file.exists());

    let owner = crate::auth_test_support::owner_session(&fixture.context.store)?;
    let (status, body) = stop_vm(
        owner,
        State(Arc::clone(&fixture.context)),
        AxumPath(vm_id.as_str().to_owned()),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(body.0.deleted_scratch.is_none());
    assert_eq!(
        stopped_vms.lock().await.as_slice(),
        &[vm_id.as_str().to_owned()]
    );
    assert!(!agentd_file.exists());

    fixture.shutdown_context().await;
    Ok(())
}

#[tokio::test]
async fn delete_local_project_never_deletes_user_files_even_with_delete_files_enabled()
-> Result<(), ApiTestError> {
    let (fixture, defer_signal) = StopVmRouteFixture::new("bs-delete-local").await?;
    drop(defer_signal);
    let owner = crate::auth_test_support::owner_session(&fixture.context.store)?;

    let user_repo = TempDir::new("bs-local-user-files")?;
    let user_file = user_repo.path.join("important.txt");
    fs::write(&user_file, "user-owned file\n")?;
    let init_out = Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .arg("init")
        .arg("-b")
        .arg("main")
        .arg(&user_repo.path)
        .output()?;
    assert!(init_out.status.success());
    let add_out = Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .arg("-C")
        .arg(&user_repo.path)
        .args(["add", "important.txt"])
        .output()?;
    assert!(add_out.status.success());
    let commit_out = Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .arg("-C")
        .arg(&user_repo.path)
        .args(["commit", "-m", "initial"])
        .output()?;
    assert!(commit_out.status.success());

    let (_, Json(created)) = create_project(
        owner.clone(),
        State(Arc::clone(&fixture.context)),
        Json(CreateProjectRequest::Local {
            name: String::from("User Local"),
            root_path: user_repo.path.to_string_lossy().into_owned(),
            on_conflict: None,
        }),
    )
    .await?;
    assert!(!created.has_managed_files);

    let wt_id = WorktreeId::new("wt-local-sec");
    let wt_created = git_repos::create_worktree(
        &fixture.context.data_dir,
        &user_repo.path.join(".git"),
        &ProjectId::new(created.id.clone()),
        &wt_id,
        "feat/local-wt",
    )?;
    let wt_path = wt_created.path.clone();
    let created_wt = fixture.context.store.create_worktree(&NewProjectWorktree {
        id: wt_id,
        project_id: ProjectId::new(created.id.clone()),
        name: String::from("feat/local-wt"),
        branch: Some(String::from("feat/local-wt")),
        path: wt_path.to_string_lossy().into_owned(),
        is_primary: false,
    })?;
    assert!(!created_wt.is_primary);

    let Json(listed) = list_projects(owner.clone(), State(Arc::clone(&fixture.context))).await?;
    assert!(
        listed
            .iter()
            .any(|p| p.id == created.id && p.has_managed_files)
    );

    let del_status = delete_project(
        owner.clone(),
        State(Arc::clone(&fixture.context)),
        AxumPath(created.id.clone()),
        Query(DeleteProjectQuery {
            force: Some(1),
            delete_files: Some(1),
        }),
    )
    .await?;
    assert_eq!(del_status, StatusCode::NO_CONTENT);
    assert!(user_file.is_file());
    assert_eq!(fs::read_to_string(&user_file)?, "user-owned file\n");
    assert!(!wt_path.exists());

    fixture.shutdown_context().await;
    Ok(())
}

#[tokio::test]
async fn delete_managed_project_keeps_files_by_default_and_allows_readopting_kept_repo_and_scratch()
-> Result<(), ApiTestError> {
    let (fixture, defer_signal) = StopVmRouteFixture::new("bs-delete-managed").await?;
    drop(defer_signal);
    let owner = crate::auth_test_support::owner_session(&fixture.context.store)?;

    let (_, Json(managed)) = create_project(
        owner.clone(),
        State(Arc::clone(&fixture.context)),
        Json(CreateProjectRequest::InitGit {
            name: String::from("Managed Kept"),
            default_branch: Some(String::from("main")),
        }),
    )
    .await?;
    assert!(managed.has_managed_files);
    assert_eq!(managed.source_kind, ProjectSourceKindWire::ManagedGit);

    let worktrees = fixture
        .context
        .store
        .list_worktrees(&ProjectId::new(managed.id.clone()))?;
    assert_eq!(worktrees.len(), 1);
    let primary_wt_path = PathBuf::from(&worktrees[0].path);
    let dirty_note = primary_wt_path.join("wip.txt");
    fs::write(&dirty_note, "unsaved managed work\n")?;

    let keep_status = delete_project(
        owner.clone(),
        State(Arc::clone(&fixture.context)),
        AxumPath(managed.id.clone()),
        Query(DeleteProjectQuery::default()),
    )
    .await?;
    assert_eq!(keep_status, StatusCode::NO_CONTENT);
    assert!(Path::new(&managed.root_path).is_dir());
    assert_eq!(fs::read_to_string(&dirty_note)?, "unsaved managed work\n");

    let (_, Json(readopted)) = create_project(
        owner.clone(),
        State(Arc::clone(&fixture.context)),
        Json(CreateProjectRequest::Local {
            name: String::from("Readopted Managed"),
            root_path: managed.root_path.clone(),
            on_conflict: None,
        }),
    )
    .await?;
    assert_eq!(readopted.source_kind, ProjectSourceKindWire::ManagedGit);
    assert_eq!(readopted.root_path, managed.root_path);
    assert_eq!(fs::read_to_string(&dirty_note)?, "unsaved managed work\n");

    let dirty_err = delete_project(
        owner.clone(),
        State(Arc::clone(&fixture.context)),
        AxumPath(readopted.id.clone()),
        Query(DeleteProjectQuery {
            delete_files: Some(1),
            force: None,
        }),
    )
    .await
    .err()
    .ok_or_else(|| ApiTestError::GitCommandFailed {
        stderr: String::from("expected dirty refusal when delete_files=1 without force"),
    })?;
    assert_eq!(dirty_err.status_code(), StatusCode::CONFLICT);
    assert_eq!(dirty_err.error_code(), "project_has_dirty_worktrees");

    let deleted_status = delete_project(
        owner.clone(),
        State(Arc::clone(&fixture.context)),
        AxumPath(readopted.id.clone()),
        Query(DeleteProjectQuery {
            delete_files: Some(1),
            force: Some(1),
        }),
    )
    .await?;
    assert_eq!(deleted_status, StatusCode::NO_CONTENT);
    assert!(!Path::new(&managed.root_path).exists());
    assert!(!primary_wt_path.exists());

    let scratch_session =
        crate::scratch::create_scratch_session_with_check(|_| false).map_err(|err| {
            ApiTestError::GitCommandFailed {
                stderr: err.to_string(),
            }
        })?;
    let scratch_file = scratch_session.dir.join("draft.txt");
    fs::write(&scratch_file, "scratch data\n")?;

    let (_, Json(adopted_scratch)) = create_project(
        owner,
        State(Arc::clone(&fixture.context)),
        Json(CreateProjectRequest::Local {
            name: String::from("Adopted Scratch"),
            root_path: scratch_session.dir.to_string_lossy().into_owned(),
            on_conflict: None,
        }),
    )
    .await?;
    assert_eq!(adopted_scratch.source_kind, ProjectSourceKindWire::Local);
    assert!(scratch_file.is_file());
    if let Err(err) = fs::remove_dir_all(&scratch_session.dir) {
        eprintln!("failed to clean test scratch dir: {err}");
    }

    fixture.shutdown_context().await;
    Ok(())
}

#[tokio::test]
async fn delete_project_preserves_adopted_project_rooted_in_kept_worktree_and_refuses_untracked_kept_without_force()
-> Result<(), ApiTestError> {
    let (fixture, defer_signal) = StopVmRouteFixture::new("bs-protect-adopted-wt").await?;
    drop(defer_signal);
    let owner = crate::auth_test_support::owner_session(&fixture.context.store)?;

    let (_, Json(proj_a)) = create_project(
        owner.clone(),
        State(Arc::clone(&fixture.context)),
        Json(CreateProjectRequest::InitGit {
            name: String::from("Project A"),
            default_branch: Some(String::from("main")),
        }),
    )
    .await?;
    let pid_a = ProjectId::new(proj_a.id.clone());

    let wt_id = WorktreeId::new("wt-adopted-b");
    let wt_created = git_repos::create_worktree(
        &fixture.context.data_dir,
        Path::new(&proj_a.root_path),
        &pid_a,
        &wt_id,
        "feat/adopted",
    )?;
    let adopted_file = wt_created.path.join("precious.txt");
    fs::write(&adopted_file, "belongs to project B\n")?;

    let (_, Json(proj_b)) = create_project(
        owner.clone(),
        State(Arc::clone(&fixture.context)),
        Json(CreateProjectRequest::Local {
            name: String::from("Project B"),
            root_path: wt_created.path.to_string_lossy().into_owned(),
            on_conflict: None,
        }),
    )
    .await?;
    assert_eq!(proj_b.source_kind, ProjectSourceKindWire::Local);

    let backup_dir = fixture
        .context
        .data_dir
        .join("worktrees")
        .join(&proj_a.id)
        .join("wt-old.kept-1234-abcd");
    fs::create_dir_all(&backup_dir)?;
    fs::write(backup_dir.join("backup.txt"), "kept backup\n")?;

    let kept_refusal = delete_project(
        owner.clone(),
        State(Arc::clone(&fixture.context)),
        AxumPath(proj_a.id.clone()),
        Query(DeleteProjectQuery {
            delete_files: Some(1),
            force: None,
        }),
    )
    .await
    .err()
    .ok_or_else(|| ApiTestError::GitCommandFailed {
        stderr: String::from("expected refusal when untracked backup exists under worktrees/<pid>"),
    })?;
    assert_eq!(kept_refusal.status_code(), StatusCode::CONFLICT);
    assert_eq!(kept_refusal.error_code(), "project_has_dirty_worktrees");

    let status = delete_project(
        owner,
        State(Arc::clone(&fixture.context)),
        AxumPath(proj_a.id.clone()),
        Query(DeleteProjectQuery {
            delete_files: Some(1),
            force: Some(1),
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(adopted_file.is_file());
    assert_eq!(fs::read_to_string(&adopted_file)?, "belongs to project B\n");
    assert!(!backup_dir.exists());

    fixture.shutdown_context().await;
    Ok(())
}

fn init_test_local_git_repo(repo_dir: &Path) -> Result<(), ApiTestError> {
    for args in [&["init", "-b", "main"][..], &["add", "."][..]] {
        let out = if args[0] == "init" {
            Command::new("git").args(args).arg(repo_dir).output()?
        } else {
            fs::write(repo_dir.join("README.md"), "hello\n")?;
            Command::new("git")
                .arg("-C")
                .arg(repo_dir)
                .args(args)
                .output()?
        };
        assert!(out.status.success());
    }
    let commit_out = Command::new("git")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .arg("-C")
        .arg(repo_dir)
        .args(["commit", "-m", "initial"])
        .output()?;
    assert!(commit_out.status.success());
    Ok(())
}

#[tokio::test]
async fn update_project_refuses_rerooting_onto_own_tracked_worktree_or_bare_repo()
-> Result<(), ApiTestError> {
    let (fixture, defer_signal) = StopVmRouteFixture::new("bs-update-proj-safety").await?;
    drop(defer_signal);
    let owner = crate::auth_test_support::owner_session(&fixture.context.store)?;

    let user_repo = TempDir::new("bs-local-reroot")?;
    init_test_local_git_repo(&user_repo.path)?;

    let (_, Json(local_proj)) = create_project(
        owner.clone(),
        State(Arc::clone(&fixture.context)),
        Json(CreateProjectRequest::Local {
            name: String::from("Local Reroot"),
            root_path: user_repo.path.to_string_lossy().into_owned(),
            on_conflict: None,
        }),
    )
    .await?;

    let wt_id = WorktreeId::new("wt-own-tracked");
    let wt_created = git_repos::create_worktree(
        &fixture.context.data_dir,
        &user_repo.path.join(".git"),
        &ProjectId::new(local_proj.id.clone()),
        &wt_id,
        "feat/own",
    )?;
    let wt_row = fixture.context.store.create_worktree(&NewProjectWorktree {
        id: wt_id,
        project_id: ProjectId::new(local_proj.id.clone()),
        name: String::from("feat/own"),
        branch: Some(String::from("feat/own")),
        path: wt_created.path.to_string_lossy().into_owned(),
        is_primary: false,
    })?;
    assert!(!wt_row.is_primary);

    let reroot_wt_err = update_project(
        owner.clone(),
        State(Arc::clone(&fixture.context)),
        AxumPath(local_proj.id.clone()),
        Json(UpdateProjectRequest {
            name: String::from("Local Reroot"),
            root_path: Some(wt_created.path.to_string_lossy().into_owned()),
        }),
    )
    .await
    .err()
    .ok_or_else(|| ApiTestError::GitCommandFailed {
        stderr: String::from("expected update_project to refuse own tracked worktree"),
    })?;
    assert_eq!(reroot_wt_err.error_code(), "managed_storage_overlap");

    let (_, Json(managed)) = create_project(
        owner.clone(),
        State(Arc::clone(&fixture.context)),
        Json(CreateProjectRequest::InitGit {
            name: String::from("Temp Managed"),
            default_branch: Some(String::from("main")),
        }),
    )
    .await?;
    let keep_managed = delete_project(
        owner.clone(),
        State(Arc::clone(&fixture.context)),
        AxumPath(managed.id.clone()),
        Query(DeleteProjectQuery::default()),
    )
    .await?;
    assert_eq!(keep_managed, StatusCode::NO_CONTENT);

    let reroot_bare_err = update_project(
        owner,
        State(Arc::clone(&fixture.context)),
        AxumPath(local_proj.id.clone()),
        Json(UpdateProjectRequest {
            name: String::from("Local Reroot"),
            root_path: Some(managed.root_path.clone()),
        }),
    )
    .await
    .err()
    .ok_or_else(|| ApiTestError::GitCommandFailed {
        stderr: String::from("expected update_project to refuse bare managed repo"),
    })?;
    assert_eq!(reroot_bare_err.error_code(), "managed_storage_overlap");

    fixture.shutdown_context().await;
    Ok(())
}

#[tokio::test]
async fn local_project_convert_checks_duplicate_root_path_before_git_init()
-> Result<(), ApiTestError> {
    let (fixture, defer_signal) = StopVmRouteFixture::new("bs-dup-convert-check").await?;
    drop(defer_signal);
    let owner = crate::auth_test_support::owner_session(&fixture.context.store)?;

    let plain_dir = TempDir::new("bs-dup-convert")?;
    let (_, Json(first_local)) = create_project(
        owner.clone(),
        State(Arc::clone(&fixture.context)),
        Json(CreateProjectRequest::Local {
            name: String::from("Plain First"),
            root_path: plain_dir.path.to_string_lossy().into_owned(),
            on_conflict: None,
        }),
    )
    .await?;
    assert_eq!(first_local.source_kind, ProjectSourceKindWire::Local);
    let dup_err = create_project(
        owner,
        State(Arc::clone(&fixture.context)),
        Json(CreateProjectRequest::Local {
            name: String::from("Plain Second"),
            root_path: plain_dir.path.to_string_lossy().into_owned(),
            on_conflict: Some(beamshift_contracts::PathConflictActionWire::Convert),
        }),
    )
    .await
    .err()
    .ok_or_else(|| ApiTestError::GitCommandFailed {
        stderr: String::from("expected duplicate root path refusal before git init"),
    })?;
    assert_eq!(dup_err.error_code(), "duplicate_root_path");
    assert!(!plain_dir.path.join(".git").exists());

    fixture.shutdown_context().await;
    Ok(())
}
