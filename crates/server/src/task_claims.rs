// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use beamshift_contracts::{
    ClaimIsolationModeWire, ClaimJumpTargetWire, ClaimLivenessWire, MANAGER_PROJECT_MOUNT_PATH,
    TaskClaimDto,
};
use beamshift_core::board::TaskId;
use beamshift_core::ledger::{ConversationId, ConversationKind, LedgerStore};
use beamshift_core::manager_session::ManagerSessionStore;
use beamshift_core::mcp_auth::McpSubject;
use beamshift_core::project::{Project, ProjectSourceKind};
use beamshift_core::subagent::{SubagentStatus, SubagentStore};
use beamshift_core::task_claim::{ClaimIsolationMode, SubjectLiveness, TaskClaim};
use beamshift_core::terminal::{TabId, TabMeta, TabState};
use beamshift_core::worktree::WorktreeStore;
use beamshift_daemon_protocol::client::DaemonClient;
use beamshift_isolated_vm::scan_live_vm_entries;
use beamshift_store::SqliteStore;
use tokio::task;

use crate::manager_runner::ManagerRunner;
use crate::manager_vm::{ManagerVmPool, TrackedVmState};
use crate::mcp_auth::McpTokenBroker;
use crate::routes::ServerContext;
use crate::session_git::{
    MAX_SMALL_OUTPUT_BYTES, MAX_STATUS_BYTES, SessionGitOperation, extract_concise_git_error,
    run_git_readonly_raw,
};
use crate::workspace_vcs::repo_worktrees::{
    has_repo_worktree_metadata_file, read_repo_worktree_metadata,
};
use crate::workspace_vcs::scan::{DirtyScanOptions, ScanCapReason, scan_dirty_repos_sync};
use crate::workspace_vcs::{WorkspaceVcsTopology, inspect_workspace_topology_sync};

const SHORT_ID_LEN: usize = 8;

pub type LivenessBatchFuture<'a> =
    Pin<Box<dyn Future<Output = HashMap<McpSubject, SubjectLiveness>> + Send + 'a>>;

pub trait ClaimLivenessProbe: Send + Sync {
    fn probe_subjects<'a>(&'a self, subjects: &'a [McpSubject]) -> LivenessBatchFuture<'a>;
}

pub async fn probe_subject(
    probe: &dyn ClaimLivenessProbe,
    subject: &McpSubject,
) -> SubjectLiveness {
    let mut results = probe.probe_subjects(std::slice::from_ref(subject)).await;
    results.remove(subject).unwrap_or(SubjectLiveness::Unknown)
}

#[derive(Clone)]
pub struct ClaimRuntime {
    pub store: Arc<SqliteStore>,
    pub liveness: Arc<dyn ClaimLivenessProbe>,
    pub daemon: Option<Arc<DaemonClient>>,
    pub mcp_auth: Option<Arc<McpTokenBroker>>,
}

impl ClaimRuntime {
    #[must_use]
    pub fn from_context(context: &ServerContext) -> Self {
        let probe = LiveClaimLivenessProbe {
            store: Arc::clone(&context.store),
            manager_runner: Some(Arc::clone(&context.manager_runner)),
            manager_vms: Some(Arc::clone(&context.manager_vms)),
            daemon: Some(Arc::clone(&context.daemon)),
            mcp_auth: Some(Arc::clone(&context.mcp_auth)),
        };
        Self::with_probe(
            Arc::clone(&context.store),
            Arc::new(probe),
            Some(Arc::clone(&context.daemon)),
            Some(Arc::clone(&context.mcp_auth)),
        )
    }

    #[must_use]
    pub fn from_parts(
        store: Arc<SqliteStore>,
        manager_runner: Arc<ManagerRunner>,
        manager_vms: Arc<ManagerVmPool>,
        daemon: Arc<DaemonClient>,
        mcp_auth: Arc<McpTokenBroker>,
    ) -> Self {
        let probe = LiveClaimLivenessProbe {
            store: Arc::clone(&store),
            manager_runner: Some(manager_runner),
            manager_vms: Some(manager_vms),
            daemon: Some(Arc::clone(&daemon)),
            mcp_auth: Some(Arc::clone(&mcp_auth)),
        };
        Self::with_probe(store, Arc::new(probe), Some(daemon), Some(mcp_auth))
    }

    #[must_use]
    pub fn with_probe(
        store: Arc<SqliteStore>,
        liveness: Arc<dyn ClaimLivenessProbe>,
        daemon: Option<Arc<DaemonClient>>,
        mcp_auth: Option<Arc<McpTokenBroker>>,
    ) -> Self {
        Self {
            store,
            liveness,
            daemon,
            mcp_auth,
        }
    }

    #[must_use]
    pub const fn store(&self) -> &Arc<SqliteStore> {
        &self.store
    }

    #[must_use]
    pub const fn daemon(&self) -> Option<&Arc<DaemonClient>> {
        self.daemon.as_ref()
    }
}

pub struct LiveClaimLivenessProbe {
    pub store: Arc<SqliteStore>,
    pub manager_runner: Option<Arc<ManagerRunner>>,
    pub manager_vms: Option<Arc<ManagerVmPool>>,
    pub daemon: Option<Arc<DaemonClient>>,
    pub mcp_auth: Option<Arc<McpTokenBroker>>,
}

enum TabsSnapshot {
    Loaded(HashMap<TabId, TabMeta>),
    Unavailable,
}

enum VmScanSnapshot {
    Loaded {
        live_ids: HashSet<String>,
        had_unreadable: bool,
    },
    Unavailable,
}

impl VmScanSnapshot {
    fn check_vm(&self, vm_id: &str) -> SubjectLiveness {
        match self {
            Self::Loaded {
                live_ids,
                had_unreadable,
            } => {
                if live_ids.contains(vm_id) {
                    SubjectLiveness::Alive
                } else if *had_unreadable {
                    SubjectLiveness::Unknown
                } else {
                    SubjectLiveness::Dead
                }
            }
            Self::Unavailable => SubjectLiveness::Unknown,
        }
    }
}

enum ConversationDbState {
    Missing,
    Present { recorded_vm_id: Option<String> },
    Error,
}

enum SubagentDbState {
    NotRunning,
    Running {
        parent_conversation_id: ConversationId,
        parent_conv: ConversationDbState,
    },
    Error,
}

impl ClaimLivenessProbe for LiveClaimLivenessProbe {
    fn probe_subjects<'a>(&'a self, subjects: &'a [McpSubject]) -> LivenessBatchFuture<'a> {
        Box::pin(async move {
            let unique: Vec<McpSubject> = deduplicate_subjects(subjects);
            if unique.is_empty() {
                return HashMap::new();
            }

            let need_tabs = unique
                .iter()
                .any(|subject| matches!(subject, McpSubject::Tab(_)));
            let tabs_snapshot = if need_tabs {
                load_tabs_snapshot(self.daemon.as_ref()).await
            } else {
                TabsSnapshot::Unavailable
            };

            let vm_scan = load_vm_scan_snapshot().await;

            let mut results = HashMap::with_capacity(unique.len());
            for subject in unique {
                let liveness = self
                    .evaluate_subject(&subject, &tabs_snapshot, &vm_scan)
                    .await;
                results.extend([(subject, liveness)]);
            }
            results
        })
    }
}

impl LiveClaimLivenessProbe {
    async fn evaluate_subject(
        &self,
        subject: &McpSubject,
        tabs_snapshot: &TabsSnapshot,
        vm_scan: &VmScanSnapshot,
    ) -> SubjectLiveness {
        match subject {
            McpSubject::CodingConversation(cid) | McpSubject::ManagerConversation(cid) => {
                let db_state = lookup_conversation_db_state(&self.store, *cid).await;
                self.evaluate_conversation_liveness(*cid, db_state, vm_scan)
                    .await
            }
            McpSubject::Subagent(sid) => match lookup_subagent_db_state(&self.store, *sid).await {
                SubagentDbState::Error => SubjectLiveness::Unknown,
                SubagentDbState::NotRunning => SubjectLiveness::Dead,
                SubagentDbState::Running {
                    parent_conversation_id,
                    parent_conv,
                } => {
                    self.evaluate_conversation_liveness(
                        parent_conversation_id,
                        parent_conv,
                        vm_scan,
                    )
                    .await
                }
            },
            McpSubject::Tab(tab_id) => self.evaluate_tab_liveness(tab_id, tabs_snapshot, vm_scan),
            McpSubject::Vm(vm_id) => vm_scan.check_vm(vm_id),
        }
    }

    async fn evaluate_conversation_liveness(
        &self,
        conv_id: ConversationId,
        db_state: ConversationDbState,
        vm_scan: &VmScanSnapshot,
    ) -> SubjectLiveness {
        let recorded_vm_id = match db_state {
            ConversationDbState::Error => return SubjectLiveness::Unknown,
            ConversationDbState::Missing => return SubjectLiveness::Dead,
            ConversationDbState::Present { recorded_vm_id } => recorded_vm_id,
        };

        if self
            .manager_runner
            .as_ref()
            .is_some_and(|runner| runner.is_busy(conv_id))
        {
            return SubjectLiveness::Alive;
        }

        let tracked_liveness = match &self.manager_vms {
            Some(pool) => match pool.tracked_vm_state(conv_id).await {
                TrackedVmState::Booting
                | TrackedVmState::Evicting
                | TrackedVmState::Active {
                    agentd_connected: true,
                    ..
                }
                | TrackedVmState::Active {
                    agentd_connected: false,
                    vm_id: None,
                } => return SubjectLiveness::Alive,
                TrackedVmState::Active {
                    agentd_connected: false,
                    vm_id: Some(vid),
                } => match vm_scan.check_vm(vid.as_str()) {
                    SubjectLiveness::Alive => return SubjectLiveness::Alive,
                    SubjectLiveness::Unknown => SubjectLiveness::Unknown,
                    SubjectLiveness::Dead => SubjectLiveness::Dead,
                },
                TrackedVmState::NotTracked => SubjectLiveness::Dead,
            },
            None => SubjectLiveness::Unknown,
        };

        if let Some(vid) = recorded_vm_id {
            match vm_scan.check_vm(&vid) {
                SubjectLiveness::Alive => return SubjectLiveness::Alive,
                SubjectLiveness::Unknown => return SubjectLiveness::Unknown,
                SubjectLiveness::Dead => {}
            }
        }

        tracked_liveness
    }

    fn evaluate_tab_liveness(
        &self,
        tab_id: &TabId,
        tabs_snapshot: &TabsSnapshot,
        vm_scan: &VmScanSnapshot,
    ) -> SubjectLiveness {
        let TabsSnapshot::Loaded(tabs) = tabs_snapshot else {
            return SubjectLiveness::Unknown;
        };
        if let Some(tab) = tabs.get(tab_id) {
            if let Some(vm_id) = tab.vm_id.as_deref() {
                return vm_scan.check_vm(vm_id);
            }
            if matches!(tab.state, TabState::Exited { .. }) {
                return SubjectLiveness::Dead;
            }
            return SubjectLiveness::Alive;
        }
        if let Some(auth) = &self.mcp_auth
            && let Some(vm_id) = auth.vm_id_for_tab(tab_id)
        {
            return vm_scan.check_vm(&vm_id);
        }
        SubjectLiveness::Dead
    }
}

fn deduplicate_subjects(subjects: &[McpSubject]) -> Vec<McpSubject> {
    let mut seen = HashSet::with_capacity(subjects.len());
    let mut unique = Vec::with_capacity(subjects.len());
    for subject in subjects {
        if seen.insert(subject.clone()) {
            unique.push(subject.clone());
        }
    }
    unique
}

async fn load_tabs_snapshot(daemon: Option<&Arc<DaemonClient>>) -> TabsSnapshot {
    let Some(client) = daemon else {
        return TabsSnapshot::Unavailable;
    };
    match client.list_tabs(None).await {
        Ok(tabs) => {
            let map = tabs.into_iter().map(|tab| (tab.id.clone(), tab)).collect();
            TabsSnapshot::Loaded(map)
        }
        Err(_) => TabsSnapshot::Unavailable,
    }
}

async fn load_vm_scan_snapshot() -> VmScanSnapshot {
    match task::spawn_blocking(scan_live_vm_entries).await {
        Ok(Ok(scan)) => VmScanSnapshot::Loaded {
            live_ids: scan.entries.into_iter().map(|entry| entry.id).collect(),
            had_unreadable: scan.had_unreadable_entries,
        },
        Ok(Err(_)) | Err(_) => VmScanSnapshot::Unavailable,
    }
}

async fn lookup_conversation_db_state(
    store: &Arc<SqliteStore>,
    conv_id: ConversationId,
) -> ConversationDbState {
    let store = Arc::clone(store);
    match task::spawn_blocking(move || {
        let conv = store.get_conversation(conv_id)?;
        if conv.is_none() {
            return Ok(ConversationDbState::Missing);
        }
        let recorded_vm_id = store
            .get_manager_session(conv_id)?
            .and_then(|session| session.vm_id)
            .map(|vm_id| vm_id.as_str().to_owned());
        Ok::<_, beamshift_store::StoreError>(ConversationDbState::Present { recorded_vm_id })
    })
    .await
    {
        Ok(Ok(state)) => state,
        Ok(Err(_)) | Err(_) => ConversationDbState::Error,
    }
}

async fn lookup_subagent_db_state(
    store: &Arc<SqliteStore>,
    subagent_id: beamshift_core::subagent::SubagentId,
) -> SubagentDbState {
    let store = Arc::clone(store);
    match task::spawn_blocking(move || {
        let Some(run) = store.get_subagent(subagent_id)? else {
            return Ok(SubagentDbState::NotRunning);
        };
        if run.status != SubagentStatus::Running {
            return Ok(SubagentDbState::NotRunning);
        }
        let conv = store.get_conversation(run.parent_conversation_id)?;
        let parent_conv = if conv.is_none() {
            ConversationDbState::Missing
        } else {
            let recorded_vm_id = store
                .get_manager_session(run.parent_conversation_id)?
                .and_then(|session| session.vm_id)
                .map(|vm_id| vm_id.as_str().to_owned());
            ConversationDbState::Present { recorded_vm_id }
        };
        Ok::<_, beamshift_store::StoreError>(SubagentDbState::Running {
            parent_conversation_id: run.parent_conversation_id,
            parent_conv,
        })
    })
    .await
    {
        Ok(Ok(state)) => state,
        Ok(Err(_)) | Err(_) => SubagentDbState::Error,
    }
}

#[must_use]
pub fn format_owner_label(subject: &McpSubject) -> String {
    match subject {
        McpSubject::CodingConversation(cid) | McpSubject::ManagerConversation(cid) => {
            format!("Session #{}", cid.as_i64())
        }
        McpSubject::Subagent(sid) => format!("Subagent #{}", sid.as_i64()),
        McpSubject::Tab(tab_id) => format!("Terminal #{}", short_id(tab_id.as_str())),
        McpSubject::Vm(vm_id) => format!("VM {}", short_id(vm_id)),
    }
}

fn short_id(raw: &str) -> &str {
    match raw.char_indices().nth(SHORT_ID_LEN) {
        Some((idx, _)) => &raw[..idx],
        None => raw,
    }
}

#[must_use]
pub const fn isolation_mode_to_wire(mode: ClaimIsolationMode) -> ClaimIsolationModeWire {
    match mode {
        ClaimIsolationMode::Worktree => ClaimIsolationModeWire::Worktree,
        ClaimIsolationMode::InTree => ClaimIsolationModeWire::InTree,
        ClaimIsolationMode::ReadOnly => ClaimIsolationModeWire::ReadOnly,
    }
}

async fn resolve_jump_targets_batch(
    runtime: &ClaimRuntime,
    subjects: &[McpSubject],
) -> HashMap<McpSubject, Option<ClaimJumpTargetWire>> {
    let unique = deduplicate_subjects(subjects);
    if unique.is_empty() {
        return HashMap::new();
    }

    let need_tabs = unique
        .iter()
        .any(|subject| matches!(subject, McpSubject::Tab(_) | McpSubject::Vm(_)));
    let tabs_snapshot = if need_tabs {
        load_tabs_snapshot(runtime.daemon()).await
    } else {
        TabsSnapshot::Unavailable
    };

    let db_subjects: Vec<McpSubject> = unique
        .iter()
        .filter(|subject| {
            matches!(
                subject,
                McpSubject::CodingConversation(_)
                    | McpSubject::ManagerConversation(_)
                    | McpSubject::Subagent(_)
            )
        })
        .cloned()
        .collect();
    let db_targets: HashMap<McpSubject, Option<ClaimJumpTargetWire>> = if db_subjects.is_empty() {
        HashMap::new()
    } else {
        let store = Arc::clone(runtime.store());
        task::spawn_blocking(move || resolve_db_jump_targets(&store, &db_subjects))
            .await
            .unwrap_or_default()
    };

    let mut result = HashMap::with_capacity(unique.len());
    for subject in unique {
        let target = match &subject {
            McpSubject::CodingConversation(_)
            | McpSubject::ManagerConversation(_)
            | McpSubject::Subagent(_) => db_targets.get(&subject).cloned().flatten(),
            McpSubject::Tab(tab_id) => match &tabs_snapshot {
                TabsSnapshot::Loaded(tabs) if tabs.contains_key(tab_id) => {
                    Some(ClaimJumpTargetWire::TerminalTab {
                        tab_id: tab_id.as_str().to_owned(),
                    })
                }
                _ => None,
            },
            McpSubject::Vm(vm_id) => match &tabs_snapshot {
                TabsSnapshot::Loaded(tabs) => tabs
                    .values()
                    .find(|tab| tab.vm_id.as_deref() == Some(vm_id.as_str()))
                    .map(|tab| ClaimJumpTargetWire::TerminalTab {
                        tab_id: tab.id.as_str().to_owned(),
                    }),
                TabsSnapshot::Unavailable => None,
            },
        };
        drop(result.insert(subject, target));
    }
    result
}

fn resolve_db_jump_targets(
    store: &SqliteStore,
    subjects: &[McpSubject],
) -> HashMap<McpSubject, Option<ClaimJumpTargetWire>> {
    let mut targets = HashMap::with_capacity(subjects.len());
    for subject in subjects {
        let target = match subject {
            McpSubject::CodingConversation(cid) | McpSubject::ManagerConversation(cid) => {
                conversation_jump_target(store, *cid)
            }
            McpSubject::Subagent(sid) => store
                .get_subagent(*sid)
                .ok()
                .flatten()
                .and_then(|run| conversation_jump_target(store, run.parent_conversation_id)),
            McpSubject::Tab(_) | McpSubject::Vm(_) => None,
        };
        drop(targets.insert(subject.clone(), target));
    }
    targets
}

fn conversation_jump_target(
    store: &SqliteStore,
    conv_id: ConversationId,
) -> Option<ClaimJumpTargetWire> {
    let conv = store.get_conversation(conv_id).ok()??;
    match conv.kind {
        ConversationKind::Manager => Some(ClaimJumpTargetWire::ManagerChat {
            conversation_id: conv.id.as_i64(),
        }),
        ConversationKind::Coding => Some(ClaimJumpTargetWire::SessionChat {
            conversation_id: conv.id.as_i64(),
        }),
        ConversationKind::Subagent | ConversationKind::Scratch => None,
    }
}

#[must_use]
pub const fn liveness_to_wire(liveness: SubjectLiveness) -> ClaimLivenessWire {
    match liveness {
        SubjectLiveness::Alive => ClaimLivenessWire::Alive,
        SubjectLiveness::Dead => ClaimLivenessWire::Dead,
        SubjectLiveness::Unknown => ClaimLivenessWire::Unknown,
    }
}

pub async fn build_claim_dto(runtime: &ClaimRuntime, claim: &TaskClaim) -> TaskClaimDto {
    let mut map = build_project_claim_dtos(runtime, std::slice::from_ref(claim)).await;
    map.remove(&claim.task_id).unwrap_or_else(|| TaskClaimDto {
        task_id: claim.task_id.as_i64(),
        isolation_mode: isolation_mode_to_wire(claim.isolation_mode),
        canonical_path: claim.canonical_path.clone(),
        owner_subject: claim.owner_subject.to_string(),
        owner_label: claim.owner_label.clone(),
        jump_target: None,
        owner_alive: false,
        liveness: ClaimLivenessWire::Unknown,
        claimed_at: claim.claimed_at,
    })
}

pub async fn build_project_claim_dtos(
    runtime: &ClaimRuntime,
    claims: &[TaskClaim],
) -> HashMap<TaskId, TaskClaimDto> {
    if claims.is_empty() {
        return HashMap::new();
    }
    let subjects: Vec<McpSubject> = claims
        .iter()
        .map(|claim| claim.owner_subject.clone())
        .collect();
    let liveness_map = runtime.liveness.probe_subjects(&subjects).await;
    let jump_targets = resolve_jump_targets_batch(runtime, &subjects).await;

    let mut result = HashMap::with_capacity(claims.len());
    for claim in claims {
        let liveness = liveness_map
            .get(&claim.owner_subject)
            .copied()
            .unwrap_or(SubjectLiveness::Unknown);
        let jump_target = jump_targets
            .get(&claim.owner_subject)
            .cloned()
            .unwrap_or(None);
        let dto = TaskClaimDto {
            task_id: claim.task_id.as_i64(),
            isolation_mode: isolation_mode_to_wire(claim.isolation_mode),
            canonical_path: claim.canonical_path.clone(),
            owner_subject: claim.owner_subject.to_string(),
            owner_label: claim.owner_label.clone(),
            jump_target,
            owner_alive: liveness == SubjectLiveness::Alive,
            liveness: liveness_to_wire(liveness),
            claimed_at: claim.claimed_at,
        };
        drop(result.insert(claim.task_id, dto));
    }
    result
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimPathError {
    MissingPath { isolation_mode: ClaimIsolationMode },
    UnexpectedPathForReadOnly,
    PrimaryCheckoutUnavailable,
    PathNotAccessible,
    InTreeMustMatchPrimary { primary_root: String },
    WorktreeEqualsPrimaryCheckout { path: String },
    WorktreeInsidePrimaryRepo { path: String, primary_root: String },
    DirtyWorkingTree { path: String, summary: String },
    GitCommandFailed { path: String, message: String },
}

impl fmt::Display for ClaimPathError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingPath { isolation_mode } => write!(
                formatter,
                "Isolation mode '{isolation_mode}' requires an isolated working directory path (or a session running inside an isolated worktree)."
            ),
            Self::UnexpectedPathForReadOnly => formatter
                .write_str("Isolation mode 'read_only' must not provide a working directory path."),
            Self::PrimaryCheckoutUnavailable => formatter
                .write_str("Primary project checkout directory is not available for this project."),
            Self::PathNotAccessible => formatter
                .write_str("Requested path is not an accessible checkout for this project."),
            Self::InTreeMustMatchPrimary { primary_root } => write!(
                formatter,
                "Isolation mode 'in_tree' must target the primary project checkout ('{primary_root}')."
            ),
            Self::WorktreeEqualsPrimaryCheckout { path } => write!(
                formatter,
                "Worktree claim path '{path}' cannot be the primary project checkout. Create or pass an isolated worktree directory, or use 'in_tree' instead."
            ),
            Self::WorktreeInsidePrimaryRepo { path, primary_root } => write!(
                formatter,
                "Worktree claim path '{path}' resolves inside the primary Git checkout ('{primary_root}'). Create or pass an isolated worktree directory instead."
            ),
            Self::DirtyWorkingTree { path, summary } => write!(
                formatter,
                "Working directory '{path}' has uncommitted Git changes ({summary}). Clean or commit changes before starting a fresh claim."
            ),
            Self::GitCommandFailed { path, message } => write!(
                formatter,
                "Failed to verify Git state in '{path}': {message}"
            ),
        }
    }
}

impl Error for ClaimPathError {}

#[derive(Debug, Clone)]
pub struct ProjectCheckoutContext {
    pub primary_checkout: PathBuf,
    pub caller_host_root: PathBuf,
    pub registered_worktrees: Vec<PathBuf>,
}

pub async fn resolve_project_checkout_context(
    runtime: &ClaimRuntime,
    subject: &McpSubject,
    project: &Project,
) -> Result<ProjectCheckoutContext, ClaimPathError> {
    let store = Arc::clone(runtime.store());
    let project_id = project.id.clone();
    let project_root = project.root_path.clone();
    let source_kind = project.source_kind;
    let subject_for_db = subject.clone();

    let (primary_checkout, registered_worktrees, conv_worktree_path) =
        task::spawn_blocking(move || {
            let worktrees = store.list_worktrees(&project_id).unwrap_or_default();
            let primary = match source_kind {
                ProjectSourceKind::ManagedGit => store
                    .get_primary_worktree(&project_id)
                    .ok()
                    .flatten()
                    .map(|wt| PathBuf::from(wt.path)),
                ProjectSourceKind::Local => Some(PathBuf::from(&project_root)),
            };
            let wt_paths: Vec<PathBuf> = worktrees
                .into_iter()
                .map(|wt| PathBuf::from(wt.path))
                .collect();
            let conv_path = resolve_subject_conversation_worktree(&store, &subject_for_db);
            (primary, wt_paths, conv_path)
        })
        .await
        .map_err(|_| ClaimPathError::PrimaryCheckoutUnavailable)?;

    let primary_checkout = primary_checkout.ok_or(ClaimPathError::PrimaryCheckoutUnavailable)?;
    let caller_host_root = if let Some(path) = conv_worktree_path {
        path
    } else {
        resolve_runtime_caller_host_root(runtime, subject, &primary_checkout).await
    };

    Ok(ProjectCheckoutContext {
        primary_checkout,
        caller_host_root,
        registered_worktrees,
    })
}

fn resolve_subject_conversation_worktree(
    store: &SqliteStore,
    subject: &McpSubject,
) -> Option<PathBuf> {
    let conv_id = match subject {
        McpSubject::CodingConversation(cid) | McpSubject::ManagerConversation(cid) => *cid,
        McpSubject::Subagent(sid) => store.get_subagent(*sid).ok()??.parent_conversation_id,
        McpSubject::Tab(_) | McpSubject::Vm(_) => return None,
    };
    let conv = store.get_conversation(conv_id).ok()??;
    let wt_id = conv.worktree_id?;
    let wt = store.get_worktree(&wt_id).ok()??;
    Some(PathBuf::from(wt.path))
}

async fn resolve_runtime_caller_host_root(
    runtime: &ClaimRuntime,
    subject: &McpSubject,
    primary_checkout: &Path,
) -> PathBuf {
    match subject {
        McpSubject::Tab(tab_id) => {
            let mut candidate_vm_id = None;
            if let Some(client) = runtime.daemon()
                && let Ok(Some(tab)) = client.get_tab(tab_id).await
            {
                if let Some(workdir) = tab.workdir
                    && !workdir.trim().is_empty()
                {
                    return PathBuf::from(workdir);
                }
                candidate_vm_id = tab.vm_id;
            }
            if candidate_vm_id.is_none()
                && let Some(auth) = &runtime.mcp_auth
            {
                candidate_vm_id = auth.vm_id_for_tab(tab_id);
            }
            if let Some(vm_id) = candidate_vm_id
                && let Some(vm_path) = lookup_vm_workdir(vm_id).await
            {
                return vm_path;
            }
            primary_checkout.to_path_buf()
        }
        McpSubject::Vm(vm_id) => lookup_vm_workdir(vm_id.clone())
            .await
            .unwrap_or_else(|| primary_checkout.to_path_buf()),
        McpSubject::CodingConversation(_)
        | McpSubject::ManagerConversation(_)
        | McpSubject::Subagent(_) => primary_checkout.to_path_buf(),
    }
}

async fn lookup_vm_workdir(vm_id: String) -> Option<PathBuf> {
    task::spawn_blocking(move || {
        let scan = scan_live_vm_entries().ok()?;
        scan.entries
            .into_iter()
            .find(|entry| entry.id == vm_id)
            .and_then(|entry| entry.project_path)
            .map(PathBuf::from)
    })
    .await
    .ok()
    .flatten()
}

pub fn resolve_and_verify_claim_path(
    isolation_mode: ClaimIsolationMode,
    raw_path: Option<&str>,
    checkout: &ProjectCheckoutContext,
    reusing_dead_claim_path: Option<&str>,
) -> Result<Option<String>, ClaimPathError> {
    match isolation_mode {
        ClaimIsolationMode::ReadOnly => {
            if raw_path.is_some_and(|value| !value.trim().is_empty()) {
                return Err(ClaimPathError::UnexpectedPathForReadOnly);
            }
            Ok(None)
        }
        ClaimIsolationMode::InTree => {
            resolve_and_verify_in_tree(raw_path, checkout, reusing_dead_claim_path)
        }
        ClaimIsolationMode::Worktree => {
            resolve_and_verify_worktree(raw_path, checkout, reusing_dead_claim_path)
        }
    }
}

fn canonicalize_primary_root(primary_checkout: &Path) -> Result<PathBuf, ClaimPathError> {
    let canonical = fs::canonicalize(primary_checkout)
        .map_err(|_| ClaimPathError::PrimaryCheckoutUnavailable)?;
    if !canonical.is_dir() {
        return Err(ClaimPathError::PrimaryCheckoutUnavailable);
    }
    match git_toplevel(&canonical)? {
        GitRepoLookup::Value(toplevel) => Ok(toplevel),
        GitRepoLookup::NotAGitRepo => Ok(canonical),
    }
}

fn resolve_and_verify_in_tree(
    raw_path: Option<&str>,
    checkout: &ProjectCheckoutContext,
    reusing_dead_claim_path: Option<&str>,
) -> Result<Option<String>, ClaimPathError> {
    let primary_root = canonicalize_primary_root(&checkout.primary_checkout)?;
    let trimmed_raw = raw_path.map(str::trim).filter(|s| !s.is_empty());

    if let Some(raw) = trimmed_raw {
        let candidate = map_guest_or_relative_path(raw, &checkout.caller_host_root);
        let canonical =
            fs::canonicalize(&candidate).map_err(|_| ClaimPathError::PathNotAccessible)?;
        if !canonical.is_dir() {
            return Err(ClaimPathError::PathNotAccessible);
        }
        if canonical != primary_root {
            let known_project_path = canonical.starts_with(&primary_root)
                || checkout
                    .registered_worktrees
                    .iter()
                    .filter_map(|wt| fs::canonicalize(wt).ok())
                    .any(|wt| canonical.starts_with(&wt));
            if known_project_path {
                return Err(ClaimPathError::InTreeMustMatchPrimary {
                    primary_root: primary_root.display().to_string(),
                });
            }
            return Err(ClaimPathError::PathNotAccessible);
        }
    }

    let canonical_str = primary_root.to_string_lossy().into_owned();
    let allow_dirty = reusing_dead_claim_path == Some(canonical_str.as_str());
    if !allow_dirty {
        verify_git_clean(&primary_root)?;
    }
    Ok(Some(canonical_str))
}

struct PrimaryRepoIdentity {
    checkout_canon: PathBuf,
    root: PathBuf,
    common_dir: Option<PathBuf>,
    git_dir: Option<PathBuf>,
}

enum LinkedWorktreeCheck {
    Valid(PathBuf),
    InsidePrimaryCheckout,
    UnrelatedRepo,
    InvalidLinkedWorktree,
    NotAGitRepo,
}

fn resolve_primary_repo_identity(
    primary_checkout: &Path,
) -> Result<PrimaryRepoIdentity, ClaimPathError> {
    let checkout_canon = fs::canonicalize(primary_checkout)
        .map_err(|_| ClaimPathError::PrimaryCheckoutUnavailable)?;
    if !checkout_canon.is_dir() {
        return Err(ClaimPathError::PrimaryCheckoutUnavailable);
    }
    let primary_toplevel = match git_toplevel(&checkout_canon)? {
        GitRepoLookup::Value(toplevel) => Some(toplevel),
        GitRepoLookup::NotAGitRepo => None,
    };
    let root = primary_toplevel.unwrap_or_else(|| checkout_canon.clone());
    let common_dir = match git_common_dir(&checkout_canon)? {
        GitRepoLookup::Value(common) => Some(common),
        GitRepoLookup::NotAGitRepo => None,
    };
    let git_dir = match git_dir(&checkout_canon)? {
        GitRepoLookup::Value(dir) => Some(dir),
        GitRepoLookup::NotAGitRepo => None,
    };
    Ok(PrimaryRepoIdentity {
        checkout_canon,
        root,
        common_dir,
        git_dir,
    })
}

fn resolve_and_verify_worktree(
    raw_path: Option<&str>,
    checkout: &ProjectCheckoutContext,
    reusing_dead_claim_path: Option<&str>,
) -> Result<Option<String>, ClaimPathError> {
    let primary = resolve_primary_repo_identity(&checkout.primary_checkout)?;
    let canonical = if let Some(raw) = raw_path.map(str::trim).filter(|s| !s.is_empty()) {
        let candidate = map_guest_or_relative_path(raw, &checkout.caller_host_root);
        fs::canonicalize(&candidate).map_err(|_| ClaimPathError::PathNotAccessible)?
    } else {
        let caller_canon = fs::canonicalize(&checkout.caller_host_root).map_err(|_| {
            ClaimPathError::MissingPath {
                isolation_mode: ClaimIsolationMode::Worktree,
            }
        })?;
        if !caller_canon.is_dir()
            || caller_canon == primary.checkout_canon
            || caller_canon == primary.root
        {
            return Err(ClaimPathError::MissingPath {
                isolation_mode: ClaimIsolationMode::Worktree,
            });
        }
        caller_canon
    };
    if !canonical.is_dir() {
        return Err(ClaimPathError::PathNotAccessible);
    }

    let normalized = resolve_worktree_root(&canonical, &primary, checkout)?;

    let normalized_str = normalized.to_string_lossy().into_owned();
    let allow_dirty = reusing_dead_claim_path == Some(normalized_str.as_str());
    if !allow_dirty {
        verify_git_clean(&normalized)?;
    }

    Ok(Some(normalized_str))
}

fn resolve_worktree_root(
    canonical: &Path,
    primary: &PrimaryRepoIdentity,
    checkout: &ProjectCheckoutContext,
) -> Result<PathBuf, ClaimPathError> {
    if canonical == primary.checkout_canon || canonical == primary.root {
        return Err(ClaimPathError::WorktreeEqualsPrimaryCheckout {
            path: canonical.display().to_string(),
        });
    }
    if primary.checkout_canon.starts_with(canonical) || primary.root.starts_with(canonical) {
        return Err(ClaimPathError::PathNotAccessible);
    }

    if canonical.starts_with(&primary.checkout_canon) || canonical.starts_with(&primary.root) {
        return match verify_linked_worktree_of_primary(canonical, primary)? {
            LinkedWorktreeCheck::Valid(toplevel) => Ok(toplevel),
            LinkedWorktreeCheck::UnrelatedRepo => Err(ClaimPathError::PathNotAccessible),
            LinkedWorktreeCheck::InsidePrimaryCheckout
            | LinkedWorktreeCheck::InvalidLinkedWorktree
            | LinkedWorktreeCheck::NotAGitRepo => Err(ClaimPathError::WorktreeInsidePrimaryRepo {
                path: canonical.display().to_string(),
                primary_root: primary.root.display().to_string(),
            }),
        };
    }

    let canonical_registered: Vec<PathBuf> = checkout
        .registered_worktrees
        .iter()
        .filter_map(|wt| fs::canonicalize(wt).ok())
        .filter(|wt| !paths_overlap_buf(wt, &primary.root))
        .collect();
    let caller_root_canon = fs::canonicalize(&checkout.caller_host_root)
        .ok()
        .filter(|root| root.is_dir() && !paths_overlap_buf(root, &primary.root));

    let within_registered = canonical_registered
        .iter()
        .any(|wt| canonical.starts_with(wt));
    let within_caller_root = caller_root_canon
        .as_deref()
        .is_some_and(|root| canonical.starts_with(root));

    if within_registered || within_caller_root {
        let matched_repo_wt = canonical_registered
            .iter()
            .find(|wt| canonical.starts_with(wt) && has_repo_worktree_metadata_file(wt))
            .cloned()
            .or_else(|| {
                caller_root_canon
                    .as_deref()
                    .filter(|root| {
                        canonical.starts_with(root) && has_repo_worktree_metadata_file(root)
                    })
                    .map(Path::to_path_buf)
            });
        let normalized = if let Some(repo_wt) = matched_repo_wt {
            repo_wt
        } else {
            match git_toplevel(canonical)? {
                GitRepoLookup::Value(toplevel) => toplevel,
                GitRepoLookup::NotAGitRepo => canonical.to_path_buf(),
            }
        };
        if normalized == primary.checkout_canon || normalized == primary.root {
            return Err(ClaimPathError::WorktreeEqualsPrimaryCheckout {
                path: normalized.display().to_string(),
            });
        }
        if primary.checkout_canon.starts_with(&normalized) || primary.root.starts_with(&normalized)
        {
            return Err(ClaimPathError::PathNotAccessible);
        }
        if normalized.starts_with(&primary.checkout_canon) || normalized.starts_with(&primary.root)
        {
            return Err(ClaimPathError::WorktreeInsidePrimaryRepo {
                path: normalized.display().to_string(),
                primary_root: primary.root.display().to_string(),
            });
        }
        return Ok(normalized);
    }

    match verify_linked_worktree_of_primary(canonical, primary) {
        Ok(LinkedWorktreeCheck::Valid(toplevel)) => Ok(toplevel),
        Ok(
            LinkedWorktreeCheck::InsidePrimaryCheckout
            | LinkedWorktreeCheck::UnrelatedRepo
            | LinkedWorktreeCheck::InvalidLinkedWorktree
            | LinkedWorktreeCheck::NotAGitRepo,
        )
        | Err(_) => Err(ClaimPathError::PathNotAccessible),
    }
}

fn verify_linked_worktree_of_primary(
    candidate: &Path,
    primary: &PrimaryRepoIdentity,
) -> Result<LinkedWorktreeCheck, ClaimPathError> {
    let Some(expected_common) = primary.common_dir.as_deref() else {
        return Ok(LinkedWorktreeCheck::NotAGitRepo);
    };
    match git_inside_work_tree(candidate)? {
        GitRepoLookup::NotAGitRepo => return Ok(LinkedWorktreeCheck::NotAGitRepo),
        GitRepoLookup::Value(false) => return Ok(LinkedWorktreeCheck::InsidePrimaryCheckout),
        GitRepoLookup::Value(true) => {}
    }
    let toplevel = match git_toplevel(candidate)? {
        GitRepoLookup::Value(toplevel) => toplevel,
        GitRepoLookup::NotAGitRepo => return Ok(LinkedWorktreeCheck::NotAGitRepo),
    };
    if toplevel == primary.checkout_canon || toplevel == primary.root {
        return Ok(LinkedWorktreeCheck::InsidePrimaryCheckout);
    }
    if primary.checkout_canon.starts_with(&toplevel) || primary.root.starts_with(&toplevel) {
        return Ok(LinkedWorktreeCheck::UnrelatedRepo);
    }

    let candidate_common = match git_common_dir(&toplevel)? {
        GitRepoLookup::Value(common) => common,
        GitRepoLookup::NotAGitRepo => return Ok(LinkedWorktreeCheck::NotAGitRepo),
    };
    if candidate_common != expected_common {
        return Ok(LinkedWorktreeCheck::UnrelatedRepo);
    }

    if !is_genuine_linked_worktree_layout(&toplevel, expected_common, primary.git_dir.as_deref())? {
        return Ok(LinkedWorktreeCheck::InvalidLinkedWorktree);
    }
    Ok(LinkedWorktreeCheck::Valid(toplevel))
}

fn is_genuine_linked_worktree_layout(
    toplevel: &Path,
    expected_common: &Path,
    primary_git_dir: Option<&Path>,
) -> Result<bool, ClaimPathError> {
    let dot_git = toplevel.join(".git");
    let Ok(dot_git_meta) = fs::symlink_metadata(&dot_git) else {
        return Ok(false);
    };
    if !dot_git_meta.file_type().is_file() {
        return Ok(false);
    }

    let candidate_git_dir = match git_dir(toplevel)? {
        GitRepoLookup::Value(dir) => dir,
        GitRepoLookup::NotAGitRepo => return Ok(false),
    };
    if candidate_git_dir == expected_common || primary_git_dir == Some(candidate_git_dir.as_path())
    {
        return Ok(false);
    }

    let Ok(worktrees_admin_dir) = fs::canonicalize(expected_common.join("worktrees")) else {
        return Ok(false);
    };
    if candidate_git_dir.parent() != Some(worktrees_admin_dir.as_path()) {
        return Ok(false);
    }

    let backlink_file = candidate_git_dir.join("gitdir");
    let Ok(backlink_meta) = fs::symlink_metadata(&backlink_file) else {
        return Ok(false);
    };
    if !backlink_meta.file_type().is_file() {
        return Ok(false);
    }
    let Ok(backlink_raw) = fs::read_to_string(&backlink_file) else {
        return Ok(false);
    };
    let backlink_trimmed = backlink_raw.trim_end_matches(['\r', '\n']);
    if backlink_trimmed.is_empty() {
        return Ok(false);
    }
    let backlink_path = Path::new(backlink_trimmed);
    let resolved_backlink = if backlink_path.is_absolute() {
        backlink_path.to_path_buf()
    } else {
        candidate_git_dir.join(backlink_path)
    };
    let Ok(backlink_canon) = fs::canonicalize(&resolved_backlink) else {
        return Ok(false);
    };
    let Ok(dot_git_canon) = fs::canonicalize(&dot_git) else {
        return Ok(false);
    };
    Ok(backlink_canon == dot_git_canon)
}

fn paths_overlap_buf(left: &Path, right: &Path) -> bool {
    left == right || left.starts_with(right) || right.starts_with(left)
}

fn map_guest_or_relative_path(raw: &str, caller_host_root: &Path) -> PathBuf {
    if raw == MANAGER_PROJECT_MOUNT_PATH {
        return caller_host_root.to_path_buf();
    }
    if let Some(rest) = raw
        .strip_prefix(MANAGER_PROJECT_MOUNT_PATH)
        .and_then(|tail| tail.strip_prefix('/'))
    {
        return caller_host_root.join(rest);
    }
    let path = Path::new(raw);
    if path.is_relative() {
        caller_host_root.join(path)
    } else {
        path.to_path_buf()
    }
}

enum GitRepoLookup<T> {
    Value(T),
    NotAGitRepo,
}

fn is_not_a_git_repo_error(stderr: &str) -> bool {
    stderr.to_ascii_lowercase().contains("not a git repository")
}

fn git_rev_parse_path(dir: &Path, flag: &str) -> Result<GitRepoLookup<PathBuf>, ClaimPathError> {
    let output = run_git_readonly_raw(
        dir,
        SessionGitOperation::RevParse,
        MAX_SMALL_OUTPUT_BYTES,
        |cmd| cmd.args(["rev-parse", flag]),
    )
    .map_err(|err| ClaimPathError::GitCommandFailed {
        path: dir.display().to_string(),
        message: err.to_string(),
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if is_not_a_git_repo_error(&stderr) {
            return Ok(GitRepoLookup::NotAGitRepo);
        }
        return Err(ClaimPathError::GitCommandFailed {
            path: dir.display().to_string(),
            message: extract_concise_git_error(&output),
        });
    }
    let raw = String::from_utf8(output.stdout).map_err(|err| ClaimPathError::GitCommandFailed {
        path: dir.display().to_string(),
        message: err.to_string(),
    })?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ClaimPathError::GitCommandFailed {
            path: dir.display().to_string(),
            message: format!("git rev-parse {flag} returned empty output"),
        });
    }
    let raw_path = PathBuf::from(trimmed);
    let resolved = if raw_path.is_absolute() {
        raw_path
    } else {
        dir.join(raw_path)
    };
    Ok(GitRepoLookup::Value(
        fs::canonicalize(&resolved).unwrap_or(resolved),
    ))
}

fn git_toplevel(dir: &Path) -> Result<GitRepoLookup<PathBuf>, ClaimPathError> {
    git_rev_parse_path(dir, "--show-toplevel")
}

fn git_common_dir(dir: &Path) -> Result<GitRepoLookup<PathBuf>, ClaimPathError> {
    git_rev_parse_path(dir, "--git-common-dir")
}

fn git_dir(dir: &Path) -> Result<GitRepoLookup<PathBuf>, ClaimPathError> {
    git_rev_parse_path(dir, "--git-dir")
}

fn git_inside_work_tree(dir: &Path) -> Result<GitRepoLookup<bool>, ClaimPathError> {
    let output = run_git_readonly_raw(
        dir,
        SessionGitOperation::RevParse,
        MAX_SMALL_OUTPUT_BYTES,
        |cmd| cmd.args(["rev-parse", "--is-inside-work-tree"]),
    )
    .map_err(|err| ClaimPathError::GitCommandFailed {
        path: dir.display().to_string(),
        message: err.to_string(),
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if is_not_a_git_repo_error(&stderr) {
            return Ok(GitRepoLookup::NotAGitRepo);
        }
        return Err(ClaimPathError::GitCommandFailed {
            path: dir.display().to_string(),
            message: extract_concise_git_error(&output),
        });
    }
    let is_inside = String::from_utf8_lossy(&output.stdout).trim() == "true";
    Ok(GitRepoLookup::Value(is_inside))
}

fn verify_git_clean(dir: &Path) -> Result<(), ClaimPathError> {
    if fs::symlink_metadata(dir.join(".git")).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(ClaimPathError::GitCommandFailed {
            path: dir.display().to_string(),
            message: String::from("Root .git symlink failed safety confinement."),
        });
    }
    let topology = inspect_workspace_topology_sync(dir);
    match topology.as_ref() {
        WorkspaceVcsTopology::SingleGit => verify_single_git_clean(dir),
        WorkspaceVcsTopology::PlainDirectory => Ok(()),
        WorkspaceVcsTopology::RepoManifest {
            parse_error: Some(err),
            ..
        } => Err(ClaimPathError::GitCommandFailed {
            path: dir.display().to_string(),
            message: format!("Failed to parse .repo manifest: {err}"),
        }),
        WorkspaceVcsTopology::RepoManifest {
            repos,
            parse_error: None,
            ..
        } => {
            let scoped_paths: Vec<String> = if has_repo_worktree_metadata_file(dir) {
                let Some(meta) = read_repo_worktree_metadata(dir) else {
                    return Err(ClaimPathError::GitCommandFailed {
                        path: dir.display().to_string(),
                        message: String::from(
                            "Invalid or unreadable .repo worktree metadata; cannot verify cleanliness.",
                        ),
                    });
                };
                meta.materialized_repos
            } else {
                repos.iter().map(|entry| entry.rel_path.clone()).collect()
            };
            verify_multi_repo_clean(dir, &scoped_paths)
        }
        WorkspaceVcsTopology::MultiGit { repos, truncated } => {
            if *truncated {
                return Err(ClaimPathError::GitCommandFailed {
                    path: dir.display().to_string(),
                    message: String::from(
                        "Nested Git repository discovery was truncated; cannot verify full workspace cleanliness.",
                    ),
                });
            }
            let scoped_paths: Vec<String> =
                repos.iter().map(|entry| entry.rel_path.clone()).collect();
            verify_multi_repo_clean(dir, &scoped_paths)
        }
    }
}

fn verify_multi_repo_clean(dir: &Path, repo_paths: &[String]) -> Result<(), ClaimPathError> {
    if repo_paths.is_empty() {
        return Ok(());
    }
    let scan = scan_dirty_repos_sync(
        dir,
        repo_paths,
        DirtyScanOptions {
            stop_on_first_dirty: false,
            ..DirtyScanOptions::default()
        },
    );
    if !scan.dirty_repos.is_empty() {
        let preview: Vec<String> = scan
            .dirty_repos
            .iter()
            .take(3)
            .map(|dirty| {
                let first = dirty.status_lines.first().map_or("dirty", String::as_str);
                format!("{}: {first}", dirty.rel_path)
            })
            .collect();
        let summary = if scan.dirty_repos.len() > 3 {
            format!(
                "{} (+{} more repos)",
                preview.join(", "),
                scan.dirty_repos.len() - 3
            )
        } else {
            preview.join(", ")
        };
        return Err(ClaimPathError::DirtyWorkingTree {
            path: dir.display().to_string(),
            summary,
        });
    }
    if !scan.failed_repos.is_empty() {
        let preview: Vec<String> = scan
            .failed_repos
            .iter()
            .take(3)
            .map(|failed| format!("{} ({})", failed.rel_path, failed.reason))
            .collect();
        let suffix = if scan.failed_repos.len() > 3 {
            format!(" (+{} more)", scan.failed_repos.len() - 3)
        } else {
            String::new()
        };
        return Err(ClaimPathError::GitCommandFailed {
            path: dir.display().to_string(),
            message: format!(
                "Failed to verify Git status in {} repositories: {}{suffix}",
                scan.failed_repos.len(),
                preview.join(", ")
            ),
        });
    }
    if scan.capped {
        let reason = scan.cap_reason.map_or("scan-limit", ScanCapReason::as_str);
        return Err(ClaimPathError::GitCommandFailed {
            path: dir.display().to_string(),
            message: format!(
                "Only verified {}/{} repositories before hitting {reason}; cannot confirm full workspace cleanliness.",
                scan.scanned_repos, scan.total_repos
            ),
        });
    }
    Ok(())
}

fn verify_single_git_clean(dir: &Path) -> Result<(), ClaimPathError> {
    match git_inside_work_tree(dir)? {
        GitRepoLookup::NotAGitRepo => return Ok(()),
        GitRepoLookup::Value(false) => {
            return Err(ClaimPathError::GitCommandFailed {
                path: dir.display().to_string(),
                message: String::from("Directory is inside a Git repository without a work tree."),
            });
        }
        GitRepoLookup::Value(true) => {}
    }

    let status_out =
        run_git_readonly_raw(dir, SessionGitOperation::Status, MAX_STATUS_BYTES, |cmd| {
            cmd.args(["status", "--porcelain"])
        })
        .map_err(|err| ClaimPathError::GitCommandFailed {
            path: dir.display().to_string(),
            message: err.to_string(),
        })?;
    if !status_out.status.success() {
        return Err(ClaimPathError::GitCommandFailed {
            path: dir.display().to_string(),
            message: extract_concise_git_error(&status_out),
        });
    }
    let stdout = String::from_utf8_lossy(&status_out.stdout);
    let dirty_lines: Vec<&str> = stdout
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty())
        .collect();
    if dirty_lines.is_empty() {
        return Ok(());
    }
    let preview = dirty_lines
        .iter()
        .take(3)
        .copied()
        .collect::<Vec<_>>()
        .join(", ");
    let summary = if dirty_lines.len() > 3 {
        format!("{preview} (+{} more)", dirty_lines.len() - 3)
    } else {
        preview
    };
    Err(ClaimPathError::DirtyWorkingTree {
        path: dir.display().to_string(),
        summary,
    })
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::Arc;

    use beamshift_contracts::MANAGER_PROJECT_MOUNT_PATH;
    use beamshift_core::ledger::{ConversationId, ConversationKind, LedgerStore};
    use beamshift_core::mcp_auth::McpSubject;
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use beamshift_core::subagent::SubagentId;
    use beamshift_core::task_claim::{ClaimIsolationMode, SubjectLiveness};
    use beamshift_core::terminal::TabId;
    use beamshift_core::worktree::{NewProjectWorktree, WorktreeId, WorktreeStore};
    use beamshift_store::SqliteStore;
    use uuid::Uuid;

    use super::{
        ClaimPathError, ClaimRuntime, ProjectCheckoutContext, format_owner_label, probe_subject,
        resolve_and_verify_claim_path, resolve_project_checkout_context,
    };

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
            fs::create_dir_all(&path)?;
            Ok(Self { path })
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.path) {
                tracing::warn!(path = %self.path.display(), %err, "cleanup failed");
            }
        }
    }

    fn run_git(dir: &Path, args: &[&str]) -> Result<(), Box<dyn Error>> {
        let out = Command::new("git").arg("-C").arg(dir).args(args).output()?;
        if !out.status.success() {
            return Err(format!(
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            )
            .into());
        }
        Ok(())
    }

    fn init_clean_repo(dir: &Path) -> Result<(), Box<dyn Error>> {
        fs::create_dir_all(dir)?;
        run_git(dir, &["init", "-b", "main"])?;
        run_git(dir, &["config", "user.name", "Test"])?;
        run_git(dir, &["config", "user.email", "test@example.com"])?;
        fs::write(dir.join("README.md"), "hello\n")?;
        run_git(dir, &["add", "README.md"])?;
        run_git(dir, &["commit", "-m", "initial"])?;
        Ok(())
    }

    #[test]
    fn owner_labels_use_plain_session_and_terminal_naming() {
        assert_eq!(
            format_owner_label(&McpSubject::CodingConversation(ConversationId::new(38))),
            "Session #38"
        );
        assert_eq!(
            format_owner_label(&McpSubject::ManagerConversation(ConversationId::new(7))),
            "Session #7"
        );
        assert_eq!(
            format_owner_label(&McpSubject::Subagent(SubagentId::new(9))),
            "Subagent #9"
        );
        assert_eq!(
            format_owner_label(&McpSubject::Tab(TabId::new("abcdef1234567890"))),
            "Terminal #abcdef12"
        );
        assert_eq!(
            format_owner_label(&McpSubject::Vm(String::from("vm123456789"))),
            "VM vm123456"
        );
    }

    #[test]
    fn hardened_git_never_executes_core_fsmonitor() -> Result<(), Box<dyn Error>> {
        let tmp = TempDir::new("beamshift-claim-fsmonitor")?;
        let primary = tmp.path.join("primary");
        init_clean_repo(&primary)?;
        let marker = tmp.path.join("fsmonitor-pwned");
        let hook_cmd = format!("sh -c 'touch \"{}\"'", marker.display());
        run_git(&primary, &["config", "core.fsmonitor", &hook_cmd])?;

        let checkout = ProjectCheckoutContext {
            primary_checkout: primary.clone(),
            caller_host_root: primary.clone(),
            registered_worktrees: Vec::new(),
        };
        let resolved =
            resolve_and_verify_claim_path(ClaimIsolationMode::InTree, None, &checkout, None)?;
        assert_eq!(
            resolved.as_deref(),
            Some(fs::canonicalize(&primary)?.to_string_lossy().as_ref())
        );
        assert!(
            !marker.exists(),
            "core.fsmonitor must never execute during claim path verification"
        );
        Ok(())
    }

    #[test]
    fn worktree_rejects_primary_overlaps_and_unrelated_host_paths_without_leaking()
    -> Result<(), Box<dyn Error>> {
        let tmp = TempDir::new("beamshift-claim-paths-reject")?;
        let primary = tmp.path.join("primary");
        init_clean_repo(&primary)?;
        let subdir = primary.join("nested");
        fs::create_dir_all(&subdir)?;

        let primary_checkout = ProjectCheckoutContext {
            primary_checkout: primary.clone(),
            caller_host_root: primary.clone(),
            registered_worktrees: Vec::new(),
        };

        assert!(matches!(
            resolve_and_verify_claim_path(
                ClaimIsolationMode::Worktree,
                Some(&primary.to_string_lossy()),
                &primary_checkout,
                None,
            ),
            Err(ClaimPathError::WorktreeEqualsPrimaryCheckout { .. })
        ));
        assert!(matches!(
            resolve_and_verify_claim_path(
                ClaimIsolationMode::Worktree,
                Some(&subdir.to_string_lossy()),
                &primary_checkout,
                None,
            ),
            Err(ClaimPathError::WorktreeInsidePrimaryRepo { .. })
        ));
        assert_eq!(
            resolve_and_verify_claim_path(
                ClaimIsolationMode::Worktree,
                Some(&tmp.path.to_string_lossy()),
                &primary_checkout,
                None,
            ),
            Err(ClaimPathError::PathNotAccessible)
        );
        assert!(matches!(
            resolve_and_verify_claim_path(
                ClaimIsolationMode::InTree,
                Some(&subdir.to_string_lossy()),
                &primary_checkout,
                None,
            ),
            Err(ClaimPathError::InTreeMustMatchPrimary { .. })
        ));

        let unrelated_dirty_repo = tmp.path.join("unrelated-secret-repo");
        init_clean_repo(&unrelated_dirty_repo)?;
        fs::write(unrelated_dirty_repo.join("top-secret-file.txt"), "secret\n")?;
        let unrelated_err = resolve_and_verify_claim_path(
            ClaimIsolationMode::Worktree,
            Some(&unrelated_dirty_repo.to_string_lossy()),
            &primary_checkout,
            None,
        );
        assert_eq!(unrelated_err, Err(ClaimPathError::PathNotAccessible));
        let rendered_err = unrelated_err
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(!rendered_err.contains("top-secret-file"));

        assert_eq!(
            resolve_and_verify_claim_path(
                ClaimIsolationMode::Worktree,
                Some("/nonexistent-beamshift-probe-path-99999"),
                &primary_checkout,
                None,
            ),
            Err(ClaimPathError::PathNotAccessible)
        );

        let non_git_copy = tmp.path.join("isolated-copy");
        fs::create_dir_all(&non_git_copy)?;
        assert_eq!(
            resolve_and_verify_claim_path(
                ClaimIsolationMode::Worktree,
                Some(&non_git_copy.to_string_lossy()),
                &primary_checkout,
                None,
            ),
            Err(ClaimPathError::PathNotAccessible)
        );
        Ok(())
    }

    #[test]
    fn worktree_normalizes_subdirectories_allows_mounted_copies_and_checks_dirty_trees()
    -> Result<(), Box<dyn Error>> {
        let tmp = TempDir::new("beamshift-claim-paths-ok")?;
        let primary = tmp.path.join("primary");
        init_clean_repo(&primary)?;

        let wt = tmp.path.join("wt-feature");
        run_git(
            &primary,
            &["worktree", "add", "-b", "feat-1", &wt.to_string_lossy()],
        )?;
        let wt_sub = wt.join("src");
        fs::create_dir_all(&wt_sub)?;
        let canonical_wt = fs::canonicalize(&wt)?.to_string_lossy().into_owned();

        let wt_checkout = ProjectCheckoutContext {
            primary_checkout: primary.clone(),
            caller_host_root: wt.clone(),
            registered_worktrees: vec![wt.clone()],
        };
        assert_eq!(
            resolve_and_verify_claim_path(
                ClaimIsolationMode::Worktree,
                Some(&wt_sub.to_string_lossy()),
                &wt_checkout,
                None,
            )?
            .as_deref(),
            Some(canonical_wt.as_str())
        );
        assert_eq!(
            resolve_and_verify_claim_path(
                ClaimIsolationMode::Worktree,
                Some(MANAGER_PROJECT_MOUNT_PATH),
                &wt_checkout,
                None,
            )?
            .as_deref(),
            Some(canonical_wt.as_str())
        );
        assert_eq!(
            resolve_and_verify_claim_path(ClaimIsolationMode::Worktree, None, &wt_checkout, None)?
                .as_deref(),
            Some(canonical_wt.as_str())
        );

        let primary_only_checkout = ProjectCheckoutContext {
            primary_checkout: primary.clone(),
            caller_host_root: primary.clone(),
            registered_worktrees: vec![wt.clone()],
        };
        assert_eq!(
            resolve_and_verify_claim_path(
                ClaimIsolationMode::Worktree,
                None,
                &primary_only_checkout,
                None,
            ),
            Err(ClaimPathError::MissingPath {
                isolation_mode: ClaimIsolationMode::Worktree,
            })
        );

        fs::write(wt.join("dirty.txt"), "uncommitted\n")?;
        assert!(matches!(
            resolve_and_verify_claim_path(
                ClaimIsolationMode::Worktree,
                Some(&wt.to_string_lossy()),
                &wt_checkout,
                None,
            ),
            Err(ClaimPathError::DirtyWorkingTree { .. })
        ));
        assert_eq!(
            resolve_and_verify_claim_path(
                ClaimIsolationMode::Worktree,
                Some(&wt.to_string_lossy()),
                &wt_checkout,
                Some(canonical_wt.as_str()),
            )?
            .as_deref(),
            Some(canonical_wt.as_str())
        );

        let non_git_copy = tmp.path.join("isolated-copy");
        fs::create_dir_all(&non_git_copy)?;
        let mounted_copy_checkout = ProjectCheckoutContext {
            primary_checkout: primary,
            caller_host_root: non_git_copy.clone(),
            registered_worktrees: Vec::new(),
        };
        assert_eq!(
            resolve_and_verify_claim_path(
                ClaimIsolationMode::Worktree,
                Some(MANAGER_PROJECT_MOUNT_PATH),
                &mounted_copy_checkout,
                None,
            )?
            .as_deref(),
            Some(fs::canonicalize(&non_git_copy)?.to_string_lossy().as_ref())
        );
        Ok(())
    }

    fn init_repo_with_ignored_cache(primary: &Path) -> Result<PathBuf, Box<dyn Error>> {
        init_clean_repo(primary)?;
        fs::write(primary.join(".gitignore"), ".cache/\n")?;
        run_git(primary, &["add", ".gitignore"])?;
        run_git(primary, &["commit", "-m", "ignore cache"])?;
        let wt_a = primary.join(".cache").join("worktrees").join("wt-a");
        fs::create_dir_all(wt_a.parent().ok_or("missing parent")?)?;
        run_git(
            primary,
            &["worktree", "add", "-b", "wt-a", &wt_a.to_string_lossy()],
        )?;
        Ok(wt_a)
    }

    #[test]
    fn worktree_allows_nested_linked_worktrees_and_normalizes_subdirs() -> Result<(), Box<dyn Error>>
    {
        let tmp = TempDir::new("beamshift-claim-nested-wt-ok")?;
        let primary = tmp.path.join("primary");
        let wt_a = init_repo_with_ignored_cache(&primary)?;
        let wt_a_sub = wt_a.join("crates");
        fs::create_dir_all(&wt_a_sub)?;
        let canonical_wt_a = fs::canonicalize(&wt_a)?.to_string_lossy().into_owned();

        let checkout = ProjectCheckoutContext {
            primary_checkout: primary,
            caller_host_root: tmp.path.join("primary"),
            registered_worktrees: Vec::new(),
        };

        for candidate in [
            wt_a.to_string_lossy().into_owned(),
            wt_a_sub.to_string_lossy().into_owned(),
            String::from(".cache/worktrees/wt-a"),
        ] {
            assert_eq!(
                resolve_and_verify_claim_path(
                    ClaimIsolationMode::Worktree,
                    Some(&candidate),
                    &checkout,
                    None,
                )?
                .as_deref(),
                Some(canonical_wt_a.as_str())
            );
        }
        Ok(())
    }

    #[test]
    fn worktree_rejects_nested_subdirs_unrelated_repos_and_forged_gitfiles()
    -> Result<(), Box<dyn Error>> {
        let tmp = TempDir::new("beamshift-claim-nested-wt-reject")?;
        let primary = tmp.path.join("primary");
        let wt_a = init_repo_with_ignored_cache(&primary)?;
        assert!(wt_a.is_dir());
        let checkout = ProjectCheckoutContext {
            primary_checkout: primary.clone(),
            caller_host_root: primary.clone(),
            registered_worktrees: Vec::new(),
        };

        let plain_sub = primary.join("subdir");
        fs::create_dir_all(&plain_sub)?;
        let forged_primary_gitdir = primary.join(".cache").join("forged-primary");
        fs::create_dir_all(&forged_primary_gitdir)?;
        fs::write(
            forged_primary_gitdir.join(".git"),
            format!("gitdir: {}\n", primary.join(".git").display()),
        )?;
        let forged_hijack = primary.join(".cache").join("forged-hijack");
        fs::create_dir_all(&forged_hijack)?;
        fs::write(
            forged_hijack.join(".git"),
            format!(
                "gitdir: {}\n",
                primary
                    .join(".git")
                    .join("worktrees")
                    .join("wt-a")
                    .display()
            ),
        )?;

        for inside_path in [
            plain_sub,
            primary.join(".git"),
            forged_primary_gitdir,
            forged_hijack,
        ] {
            assert!(matches!(
                resolve_and_verify_claim_path(
                    ClaimIsolationMode::Worktree,
                    Some(&inside_path.to_string_lossy()),
                    &checkout,
                    None,
                ),
                Err(ClaimPathError::WorktreeInsidePrimaryRepo { .. })
            ));
        }

        let unrelated_nested = primary.join(".cache").join("other");
        init_clean_repo(&unrelated_nested)?;
        fs::write(unrelated_nested.join("secret.txt"), "top-secret\n")?;
        let unrelated_err = resolve_and_verify_claim_path(
            ClaimIsolationMode::Worktree,
            Some(&unrelated_nested.to_string_lossy()),
            &checkout,
            None,
        );
        assert_eq!(unrelated_err, Err(ClaimPathError::PathNotAccessible));
        assert!(
            !unrelated_err
                .err()
                .map(|err| err.to_string())
                .unwrap_or_default()
                .contains("secret.txt")
        );

        #[cfg(unix)]
        {
            let outside_unrelated = tmp.path.join("outside-unrelated");
            init_clean_repo(&outside_unrelated)?;
            let symlink_escape = primary.join(".cache").join("worktrees").join("escape");
            std::os::unix::fs::symlink(&outside_unrelated, &symlink_escape)?;
            assert_eq!(
                resolve_and_verify_claim_path(
                    ClaimIsolationMode::Worktree,
                    Some(&symlink_escape.to_string_lossy()),
                    &checkout,
                    None,
                ),
                Err(ClaimPathError::PathNotAccessible)
            );
        }
        Ok(())
    }

    async fn assert_live_probe_and_jump_targets(
        runtime: &ClaimRuntime,
        project_id: &ProjectId,
        manager_conv_id: ConversationId,
        coding_conv_id: ConversationId,
    ) {
        assert_eq!(
            probe_subject(
                runtime.liveness.as_ref(),
                &McpSubject::Tab(TabId::new("missing-tab")),
            )
            .await,
            SubjectLiveness::Unknown
        );
        assert_eq!(
            probe_subject(
                runtime.liveness.as_ref(),
                &McpSubject::CodingConversation(coding_conv_id),
            )
            .await,
            SubjectLiveness::Unknown
        );
        assert_eq!(
            probe_subject(
                runtime.liveness.as_ref(),
                &McpSubject::CodingConversation(ConversationId::new(999_999)),
            )
            .await,
            SubjectLiveness::Dead
        );
        assert_eq!(
            probe_subject(
                runtime.liveness.as_ref(),
                &McpSubject::Subagent(SubagentId::new(999_999)),
            )
            .await,
            SubjectLiveness::Dead
        );
        let vm_state = probe_subject(
            runtime.liveness.as_ref(),
            &McpSubject::Vm(String::from("nonexistent-vm-id-beamshift-test")),
        )
        .await;
        assert!(matches!(
            vm_state,
            SubjectLiveness::Dead | SubjectLiveness::Unknown
        ));

        let manager_claim = beamshift_core::task_claim::TaskClaim {
            task_id: beamshift_core::board::TaskId::new(1),
            project_id: project_id.clone(),
            isolation_mode: ClaimIsolationMode::ReadOnly,
            canonical_path: None,
            owner_subject: McpSubject::ManagerConversation(manager_conv_id),
            owner_label: format!("Session #{}", manager_conv_id.as_i64()),
            claimed_at: 100,
        };
        assert_eq!(
            super::build_claim_dto(runtime, &manager_claim)
                .await
                .jump_target,
            Some(beamshift_contracts::ClaimJumpTargetWire::ManagerChat {
                conversation_id: manager_conv_id.as_i64()
            })
        );

        let stale_conv_claim = beamshift_core::task_claim::TaskClaim {
            task_id: beamshift_core::board::TaskId::new(2),
            project_id: project_id.clone(),
            isolation_mode: ClaimIsolationMode::ReadOnly,
            canonical_path: None,
            owner_subject: McpSubject::CodingConversation(ConversationId::new(999_999)),
            owner_label: String::from("Session #999999"),
            claimed_at: 100,
        };
        assert_eq!(
            super::build_claim_dto(runtime, &stale_conv_claim)
                .await
                .jump_target,
            None
        );
    }

    #[tokio::test]
    async fn managed_git_resolves_primary_worktree_instead_of_bare_repo()
    -> Result<(), Box<dyn Error>> {
        let tmp = TempDir::new("beamshift-managed-git-claims")?;
        let store = Arc::new(SqliteStore::open(&tmp.path)?);
        let bare = tmp.path.join("bare.git");
        fs::create_dir_all(&bare)?;
        run_git(&bare, &["init", "--bare", "-b", "main"])?;
        let primary_wt = tmp.path.join("primary-wt");
        init_clean_repo(&primary_wt)?;
        let feature_wt = tmp.path.join("feature-wt");
        run_git(
            &primary_wt,
            &[
                "worktree",
                "add",
                "-b",
                "feat",
                &feature_wt.to_string_lossy(),
            ],
        )?;

        let project_id = ProjectId::new(Uuid::new_v4().to_string());
        let project = store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("Managed"),
            root_path: bare.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::ManagedGit,
            remote_url: None,
        })?;
        let feature_id = WorktreeId::new("wt-feature");
        drop(store.create_worktree(&NewProjectWorktree {
            id: WorktreeId::new("wt-primary"),
            project_id: project_id.clone(),
            name: String::from("main"),
            path: primary_wt.to_string_lossy().into_owned(),
            branch: Some(String::from("main")),
            is_primary: true,
        })?);
        drop(store.create_worktree(&NewProjectWorktree {
            id: feature_id.clone(),
            project_id: project_id.clone(),
            name: String::from("feat"),
            path: feature_wt.to_string_lossy().into_owned(),
            branch: Some(String::from("feat")),
            is_primary: false,
        })?);

        let manager_conv =
            store.create_conversation_for_kind(&project_id, ConversationKind::Manager, None)?;
        let coding_conv = store.create_conversation_for_kind(
            &project_id,
            ConversationKind::Coding,
            Some(&feature_id),
        )?;
        let runtime = ClaimRuntime::with_probe(
            Arc::clone(&store),
            Arc::new(super::LiveClaimLivenessProbe {
                store: Arc::clone(&store),
                manager_runner: None,
                manager_vms: None,
                daemon: None,
                mcp_auth: None,
            }),
            None,
            None,
        );

        let manager_ctx = resolve_project_checkout_context(
            &runtime,
            &McpSubject::ManagerConversation(manager_conv.id),
            &project,
        )
        .await?;
        assert_eq!(manager_ctx.primary_checkout, primary_wt);
        assert_eq!(
            resolve_and_verify_claim_path(ClaimIsolationMode::InTree, None, &manager_ctx, None)?
                .as_deref(),
            Some(fs::canonicalize(&primary_wt)?.to_string_lossy().as_ref())
        );

        let coding_ctx = resolve_project_checkout_context(
            &runtime,
            &McpSubject::CodingConversation(coding_conv.id),
            &project,
        )
        .await?;
        assert_eq!(coding_ctx.caller_host_root, feature_wt);
        assert_eq!(
            resolve_and_verify_claim_path(
                ClaimIsolationMode::Worktree,
                Some(MANAGER_PROJECT_MOUNT_PATH),
                &coding_ctx,
                None,
            )?
            .as_deref(),
            Some(fs::canonicalize(&feature_wt)?.to_string_lossy().as_ref())
        );

        assert_live_probe_and_jump_targets(&runtime, &project_id, manager_conv.id, coding_conv.id)
            .await;
        Ok(())
    }

    #[test]
    fn rejects_forged_repo_worktree_json_root_git_symlink_and_broken_manifest()
    -> Result<(), Box<dyn Error>> {
        let tmp = TempDir::new("beamshift-claim-repo-sec")?;
        let primary = tmp.path.join("primary");
        fs::create_dir_all(primary.join(".repo/manifests"))?;
        fs::write(
            primary.join(".repo/manifests/default.xml"),
            r#"<manifest><project name="p/app" path="apps/app" /></manifest>"#,
        )?;
        std::os::unix::fs::symlink("manifests/default.xml", primary.join(".repo/manifest.xml"))?;
        init_clean_repo(&primary.join("apps/app"))?;

        let forged_outside = tmp.path.join("forged-external");
        fs::create_dir_all(forged_outside.join(".repo"))?;
        let canonical_primary = fs::canonicalize(&primary)?;
        fs::write(
            forged_outside.join(".repo/beamshift-worktree.json"),
            format!(
                r#"{{"primary_root":"{}","branch":"feat","materialized_repos":[]}}"#,
                canonical_primary.display()
            ),
        )?;

        let checkout = ProjectCheckoutContext {
            primary_checkout: primary.clone(),
            caller_host_root: primary.clone(),
            registered_worktrees: Vec::new(),
        };
        assert_eq!(
            resolve_and_verify_claim_path(
                ClaimIsolationMode::Worktree,
                Some(&forged_outside.to_string_lossy()),
                &checkout,
                None,
            ),
            Err(ClaimPathError::PathNotAccessible)
        );

        fs::write(
            primary.join(".repo/manifests/default.xml"),
            "<manifest><broken",
        )?;
        assert!(matches!(
            resolve_and_verify_claim_path(ClaimIsolationMode::InTree, None, &checkout, None),
            Err(ClaimPathError::GitCommandFailed { .. })
        ));

        let symlink_root = tmp.path.join("symlink-root");
        let outside_repo = tmp.path.join("outside-repo");
        init_clean_repo(&outside_repo)?;
        fs::create_dir_all(&symlink_root)?;
        std::os::unix::fs::symlink(outside_repo.join(".git"), symlink_root.join(".git"))?;
        let symlink_checkout = ProjectCheckoutContext {
            primary_checkout: symlink_root.clone(),
            caller_host_root: symlink_root,
            registered_worktrees: Vec::new(),
        };
        assert!(matches!(
            resolve_and_verify_claim_path(
                ClaimIsolationMode::InTree,
                None,
                &symlink_checkout,
                None,
            ),
            Err(ClaimPathError::GitCommandFailed { .. })
        ));
        Ok(())
    }
}
