// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::error::Error;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use beamshift_contracts::{ClaimIsolationModeWire, MANAGER_PROJECT_MOUNT_PATH, TaskClaimDto};
use beamshift_core::board::TaskId;
use beamshift_core::ledger::{ConversationId, LedgerStore};
use beamshift_core::mcp_auth::McpSubject;
use beamshift_core::project::Project;
use beamshift_core::subagent::{SubagentStatus, SubagentStore};
use beamshift_core::task_claim::{ClaimIsolationMode, TaskClaim};
use beamshift_core::terminal::TabState;
use beamshift_core::worktree::WorktreeStore;
use beamshift_daemon_protocol::client::DaemonClient;
use beamshift_isolated_vm::try_is_vm_running;
use beamshift_store::SqliteStore;
use tokio::task;

use crate::manager_vm::ManagerVmPool;
use crate::routes::ServerContext;

const SHORT_ID_LEN: usize = 8;

#[derive(Clone, Copy)]
pub enum ClaimLivenessRuntime<'a> {
    Live {
        store: &'a Arc<SqliteStore>,
        manager_vms: Option<&'a Arc<ManagerVmPool>>,
        daemon: Option<&'a Arc<DaemonClient>>,
    },
    #[cfg(test)]
    Fixed {
        store: &'a Arc<SqliteStore>,
        alive: bool,
    },
}

impl<'a> ClaimLivenessRuntime<'a> {
    #[must_use]
    pub fn from_context(context: &'a ServerContext) -> Self {
        Self::Live {
            store: &context.store,
            manager_vms: Some(&context.manager_vms),
            daemon: Some(&context.daemon),
        }
    }

    #[must_use]
    pub const fn store(&self) -> &'a Arc<SqliteStore> {
        match self {
            Self::Live { store, .. } => store,
            #[cfg(test)]
            Self::Fixed { store, .. } => store,
        }
    }

    #[must_use]
    pub const fn daemon(&self) -> Option<&'a Arc<DaemonClient>> {
        match self {
            Self::Live { daemon, .. } => *daemon,
            #[cfg(test)]
            Self::Fixed { .. } => None,
        }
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

pub async fn is_subject_alive(runtime: ClaimLivenessRuntime<'_>, subject: &McpSubject) -> bool {
    match runtime {
        #[cfg(test)]
        ClaimLivenessRuntime::Fixed { alive, .. } => alive,
        ClaimLivenessRuntime::Live {
            store,
            manager_vms,
            daemon,
        } => is_subject_alive_live(store, manager_vms, daemon, subject).await,
    }
}

async fn is_subject_alive_live(
    store: &Arc<SqliteStore>,
    manager_vms: Option<&Arc<ManagerVmPool>>,
    daemon: Option<&Arc<DaemonClient>>,
    subject: &McpSubject,
) -> bool {
    match subject {
        McpSubject::CodingConversation(cid) | McpSubject::ManagerConversation(cid) => {
            let conv_id = *cid;
            let store = Arc::clone(store);
            let exists = matches!(
                task::spawn_blocking(move || store.get_conversation(conv_id)).await,
                Ok(Ok(Some(_)))
            );
            if !exists {
                return false;
            }
            match manager_vms {
                Some(pool) => pool.has_live_vm(conv_id).await,
                None => false,
            }
        }
        McpSubject::Subagent(sid) => {
            let subagent_id = *sid;
            let store = Arc::clone(store);
            let Ok(Ok(Some(run))) =
                task::spawn_blocking(move || store.get_subagent(subagent_id)).await
            else {
                return false;
            };
            if run.status != SubagentStatus::Running {
                return false;
            }
            match manager_vms {
                Some(pool) => pool.has_live_vm(run.parent_conversation_id).await,
                None => false,
            }
        }
        McpSubject::Tab(tab_id) => {
            let Some(client) = daemon else {
                return false;
            };
            let Ok(Some(tab)) = client.get_tab(tab_id).await else {
                return false;
            };
            if matches!(tab.state, TabState::Exited { .. }) {
                return false;
            }
            match tab.vm_id {
                Some(vm_id) => matches!(
                    task::spawn_blocking(move || try_is_vm_running(&vm_id)).await,
                    Ok(Ok(true))
                ),
                None => true,
            }
        }
        McpSubject::Vm(vm_id) => {
            let vm_id = vm_id.clone();
            matches!(
                task::spawn_blocking(move || try_is_vm_running(&vm_id)).await,
                Ok(Ok(true))
            )
        }
    }
}

pub async fn owner_jump_targets(
    store: &Arc<SqliteStore>,
    subject: &McpSubject,
) -> (Option<i64>, Option<String>) {
    match subject {
        McpSubject::CodingConversation(cid) | McpSubject::ManagerConversation(cid) => {
            (Some(cid.as_i64()), None)
        }
        McpSubject::Subagent(sid) => {
            let subagent_id = *sid;
            let store = Arc::clone(store);
            let parent_conv =
                match task::spawn_blocking(move || store.get_subagent(subagent_id)).await {
                    Ok(Ok(Some(run))) => Some(run.parent_conversation_id.as_i64()),
                    _ => None,
                };
            (parent_conv, None)
        }
        McpSubject::Tab(tab_id) => (None, Some(tab_id.as_str().to_owned())),
        McpSubject::Vm(_) => (None, None),
    }
}

pub async fn build_claim_dto(runtime: ClaimLivenessRuntime<'_>, claim: &TaskClaim) -> TaskClaimDto {
    let owner_alive = is_subject_alive(runtime, &claim.owner_subject).await;
    let (owner_conversation_id, owner_tab_id) =
        owner_jump_targets(runtime.store(), &claim.owner_subject).await;
    TaskClaimDto {
        task_id: claim.task_id.as_i64(),
        isolation_mode: isolation_mode_to_wire(claim.isolation_mode),
        canonical_path: claim.canonical_path.clone(),
        owner_subject: claim.owner_subject.to_string(),
        owner_label: claim.owner_label.clone(),
        owner_conversation_id,
        owner_tab_id,
        owner_alive,
        claimed_at: claim.claimed_at,
    }
}

pub async fn build_project_claim_dtos(
    runtime: ClaimLivenessRuntime<'_>,
    claims: &[TaskClaim],
) -> HashMap<TaskId, TaskClaimDto> {
    let mut result = HashMap::with_capacity(claims.len());
    for claim in claims {
        let dto = build_claim_dto(runtime, claim).await;
        let _prev = result.insert(claim.task_id, dto);
    }
    result
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimPathError {
    MissingPath { isolation_mode: ClaimIsolationMode },
    UnexpectedPathForReadOnly,
    PathDoesNotExist { raw: String },
    PathNotDirectory { path: String },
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
                "Isolation mode '{isolation_mode}' requires a working directory path."
            ),
            Self::UnexpectedPathForReadOnly => formatter
                .write_str("Isolation mode 'read_only' must not provide a working directory path."),
            Self::PathDoesNotExist { raw } => write!(
                formatter,
                "Working directory path '{raw}' does not exist on the host."
            ),
            Self::PathNotDirectory { path } => write!(
                formatter,
                "Working directory path '{path}' is not a directory."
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

pub async fn resolve_caller_host_root(
    runtime: ClaimLivenessRuntime<'_>,
    subject: &McpSubject,
    project: &Project,
) -> PathBuf {
    let default_root = PathBuf::from(&project.root_path);
    match subject {
        McpSubject::CodingConversation(cid) | McpSubject::ManagerConversation(cid) => {
            resolve_conversation_work_root(runtime.store(), *cid)
                .await
                .unwrap_or(default_root)
        }
        McpSubject::Subagent(sid) => {
            let subagent_id = *sid;
            let store = Arc::clone(runtime.store());
            let parent_conv =
                match task::spawn_blocking(move || store.get_subagent(subagent_id)).await {
                    Ok(Ok(Some(run))) => Some(run.parent_conversation_id),
                    _ => None,
                };
            match parent_conv {
                Some(cid) => resolve_conversation_work_root(runtime.store(), cid)
                    .await
                    .unwrap_or(default_root),
                None => default_root,
            }
        }
        McpSubject::Tab(tab_id) => {
            if let Some(client) = runtime.daemon()
                && let Ok(Some(tab)) = client.get_tab(tab_id).await
                && let Some(workdir) = tab.workdir
                && !workdir.trim().is_empty()
            {
                return PathBuf::from(workdir);
            }
            default_root
        }
        McpSubject::Vm(_) => default_root,
    }
}

async fn resolve_conversation_work_root(
    store: &Arc<SqliteStore>,
    conv_id: ConversationId,
) -> Option<PathBuf> {
    let store = Arc::clone(store);
    task::spawn_blocking(move || {
        let conv = store.get_conversation(conv_id).ok()??;
        let wt_id = conv.worktree_id?;
        let wt = store.get_worktree(&wt_id).ok()??;
        Some(PathBuf::from(wt.path))
    })
    .await
    .ok()
    .flatten()
}

pub fn resolve_and_verify_claim_path(
    isolation_mode: ClaimIsolationMode,
    raw_path: Option<&str>,
    caller_host_root: &Path,
    project_root: &Path,
    reusing_dead_claim_path: Option<&str>,
) -> Result<Option<String>, ClaimPathError> {
    match isolation_mode {
        ClaimIsolationMode::ReadOnly => {
            if raw_path.is_some_and(|value| !value.trim().is_empty()) {
                return Err(ClaimPathError::UnexpectedPathForReadOnly);
            }
            Ok(None)
        }
        ClaimIsolationMode::InTree | ClaimIsolationMode::Worktree => {
            let trimmed_raw = raw_path.map(str::trim).filter(|s| !s.is_empty());
            let candidate = if let Some(raw) = trimmed_raw {
                map_guest_or_relative_path(raw, caller_host_root)
            } else if isolation_mode == ClaimIsolationMode::InTree {
                project_root.to_path_buf()
            } else {
                return Err(ClaimPathError::MissingPath { isolation_mode });
            };
            let display_raw = raw_path
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map_or_else(|| candidate.display().to_string(), str::to_owned);
            let canonical = fs::canonicalize(&candidate)
                .map_err(|_| ClaimPathError::PathDoesNotExist { raw: display_raw })?;
            if !canonical.is_dir() {
                return Err(ClaimPathError::PathNotDirectory {
                    path: canonical.display().to_string(),
                });
            }
            let canonical_str = canonical.to_string_lossy().into_owned();

            if isolation_mode == ClaimIsolationMode::Worktree {
                verify_worktree_isolation(&canonical, project_root)?;
            }

            let allow_dirty = reusing_dead_claim_path == Some(canonical_str.as_str());
            if !allow_dirty {
                verify_git_clean(&canonical)?;
            }

            Ok(Some(canonical_str))
        }
    }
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

fn verify_worktree_isolation(
    canonical_claim_path: &Path,
    project_root: &Path,
) -> Result<(), ClaimPathError> {
    let canonical_project =
        fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
    if canonical_claim_path == canonical_project {
        return Err(ClaimPathError::WorktreeEqualsPrimaryCheckout {
            path: canonical_claim_path.display().to_string(),
        });
    }
    if let Some(primary_toplevel) = git_toplevel(&canonical_project)
        && let Some(claim_toplevel) = git_toplevel(canonical_claim_path)
        && claim_toplevel == primary_toplevel
    {
        return Err(ClaimPathError::WorktreeInsidePrimaryRepo {
            path: canonical_claim_path.display().to_string(),
            primary_root: primary_toplevel.display().to_string(),
        });
    }
    Ok(())
}

fn git_toplevel(dir: &Path) -> Option<PathBuf> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = String::from_utf8(output.stdout).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = PathBuf::from(trimmed);
    Some(fs::canonicalize(&path).unwrap_or(path))
}

fn verify_git_clean(dir: &Path) -> Result<(), ClaimPathError> {
    let inside = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output();
    let Ok(inside_out) = inside else {
        return Ok(());
    };
    if !inside_out.status.success() {
        return Ok(());
    }
    let is_inside = String::from_utf8_lossy(&inside_out.stdout).trim() == "true";
    if !is_inside {
        return Ok(());
    }

    let status_out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["status", "--porcelain"])
        .output()
        .map_err(|err| ClaimPathError::GitCommandFailed {
            path: dir.display().to_string(),
            message: err.to_string(),
        })?;
    if !status_out.status.success() {
        return Err(ClaimPathError::GitCommandFailed {
            path: dir.display().to_string(),
            message: String::from_utf8_lossy(&status_out.stderr)
                .trim()
                .to_owned(),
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

    use beamshift_contracts::MANAGER_PROJECT_MOUNT_PATH;
    use beamshift_core::ledger::ConversationId;
    use beamshift_core::mcp_auth::McpSubject;
    use beamshift_core::subagent::SubagentId;
    use beamshift_core::task_claim::ClaimIsolationMode;
    use beamshift_core::terminal::TabId;
    use uuid::Uuid;

    use super::{ClaimPathError, format_owner_label, resolve_and_verify_claim_path};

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
    fn worktree_rejects_primary_checkout_and_its_subdirectories_and_dirty_trees()
    -> Result<(), Box<dyn Error>> {
        let tmp = TempDir::new("beamshift-claim-paths")?;
        let primary = tmp.path.join("primary");
        init_clean_repo(&primary)?;
        let subdir = primary.join("nested");
        fs::create_dir_all(&subdir)?;

        let primary_err = resolve_and_verify_claim_path(
            ClaimIsolationMode::Worktree,
            Some(&primary.to_string_lossy()),
            &primary,
            &primary,
            None,
        );
        assert!(matches!(
            primary_err,
            Err(ClaimPathError::WorktreeEqualsPrimaryCheckout { .. })
        ));

        let subdir_err = resolve_and_verify_claim_path(
            ClaimIsolationMode::Worktree,
            Some(&subdir.to_string_lossy()),
            &primary,
            &primary,
            None,
        );
        assert!(matches!(
            subdir_err,
            Err(ClaimPathError::WorktreeInsidePrimaryRepo { .. })
        ));

        let wt = tmp.path.join("wt-feature");
        run_git(
            &primary,
            &["worktree", "add", "-b", "feat-1", &wt.to_string_lossy()],
        )?;
        let canonical_wt = fs::canonicalize(&wt)?.to_string_lossy().into_owned();

        let ok = resolve_and_verify_claim_path(
            ClaimIsolationMode::Worktree,
            Some(MANAGER_PROJECT_MOUNT_PATH),
            &wt,
            &primary,
            None,
        )?;
        assert_eq!(ok.as_deref(), Some(canonical_wt.as_str()));

        fs::write(wt.join("dirty.txt"), "uncommitted\n")?;
        let dirty_err = resolve_and_verify_claim_path(
            ClaimIsolationMode::Worktree,
            Some(&wt.to_string_lossy()),
            &wt,
            &primary,
            None,
        );
        assert!(matches!(
            dirty_err,
            Err(ClaimPathError::DirtyWorkingTree { .. })
        ));

        let takeover_ok = resolve_and_verify_claim_path(
            ClaimIsolationMode::Worktree,
            Some(&wt.to_string_lossy()),
            &wt,
            &primary,
            Some(canonical_wt.as_str()),
        )?;
        assert_eq!(takeover_ok.as_deref(), Some(canonical_wt.as_str()));

        let non_git_copy = tmp.path.join("isolated-copy");
        fs::create_dir_all(&non_git_copy)?;
        let copy_ok = resolve_and_verify_claim_path(
            ClaimIsolationMode::Worktree,
            Some(&non_git_copy.to_string_lossy()),
            &primary,
            &primary,
            None,
        )?;
        assert_eq!(
            copy_ok.as_deref(),
            Some(fs::canonicalize(&non_git_copy)?.to_string_lossy().as_ref())
        );

        Ok(())
    }
}
