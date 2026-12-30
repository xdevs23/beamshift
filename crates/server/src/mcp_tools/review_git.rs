// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use beamshift_core::board::{BoardStore, TaskId, TaskStatus};
use beamshift_core::mcp_auth::{McpPrincipal, McpSubject};
use beamshift_core::project::{Project, ProjectStore};
use beamshift_core::subagent::{SubagentStore, normalize_workspace_subdir};
use beamshift_core::task_checkout::TaskCheckoutStore;
use beamshift_core::task_claim::ClaimIsolationMode;
use beamshift_core::worktree::WorktreeStore;
use tokio::task;

use crate::git_hardening::is_dubious_ownership_stderr;
use crate::session_git::{
    MAX_SMALL_OUTPUT_BYTES, MAX_STATUS_BYTES, SessionGitError, SessionGitOperation,
    extract_concise_git_error, run_git_readonly_raw,
};
use crate::task_claims::{ClaimRuntime, resolve_project_checkout_context};

use super::scope::is_task_authorized_in_store;
use super::{ToolCallError, run_store};

const SAMPLE_DIRTY_PATHS_LIMIT: usize = 5;

#[derive(Debug)]
pub(super) enum ReviewGitError {
    DirtyCheckout {
        task_id: TaskId,
        dirty_count: usize,
        sample_paths: Vec<String>,
    },
    MissingClaimCheckout {
        task_id: TaskId,
    },
    BareGitRepository {
        task_id: TaskId,
    },
    GitInspect {
        task_id: TaskId,
        source: SessionGitError,
    },
}

impl fmt::Display for ReviewGitError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DirtyCheckout {
                task_id,
                dirty_count,
                sample_paths,
            } => {
                let plural = if *dirty_count == 1 {
                    "change"
                } else {
                    "changes"
                };
                let preview = sample_paths.join(", ");
                if *dirty_count > sample_paths.len() {
                    let remaining = dirty_count.saturating_sub(sample_paths.len());
                    write!(
                        formatter,
                        "Cannot move task #{task_id} to 'in_review': its Git checkout has {dirty_count} uncommitted {plural} ({preview}, and {remaining} more). Commit or clean up all uncommitted changes before moving the task to 'in_review'."
                    )
                } else {
                    write!(
                        formatter,
                        "Cannot move task #{task_id} to 'in_review': its Git checkout has {dirty_count} uncommitted {plural} ({preview}). Commit or clean up all uncommitted changes before moving the task to 'in_review'."
                    )
                }
            }
            Self::MissingClaimCheckout { task_id } => write!(
                formatter,
                "Cannot move task #{task_id} to 'in_review': its claimed checkout directory does not exist on disk."
            ),
            Self::BareGitRepository { task_id } => write!(
                formatter,
                "Cannot move task #{task_id} to 'in_review': its Git checkout is not a working tree."
            ),
            Self::GitInspect { task_id, source } => write!(
                formatter,
                "Cannot move task #{task_id} to 'in_review': failed to verify Git checkout cleanliness ({source})."
            ),
        }
    }
}

impl Error for ReviewGitError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::GitInspect { source, .. } => Some(source),
            Self::DirtyCheckout { .. }
            | Self::MissingClaimCheckout { .. }
            | Self::BareGitRepository { .. } => None,
        }
    }
}

enum CheckoutResolution {
    Skip,
    ActiveClaim(Option<PathBuf>),
    TaskCheckout {
        path: PathBuf,
        project: Project,
        workspace_subdir: String,
    },
    FallbackProject {
        project: Project,
        workspace_subdir: String,
    },
}

pub(super) async fn ensure_clean_git_for_in_review(
    claim_runtime: &ClaimRuntime,
    principal: &McpPrincipal,
    task_id: TaskId,
) -> Result<(), ToolCallError> {
    let resolution = load_checkout_resolution(claim_runtime, principal, task_id).await?;
    let checkout_dir = match resolution {
        CheckoutResolution::Skip => return Ok(()),
        CheckoutResolution::ActiveClaim(Some(path)) if path.is_dir() => path,
        CheckoutResolution::ActiveClaim(_) => {
            return Err(ToolCallError::ReviewGit(
                ReviewGitError::MissingClaimCheckout { task_id },
            ));
        }
        CheckoutResolution::TaskCheckout {
            path,
            project,
            workspace_subdir,
        } => {
            if path.is_dir() {
                path
            } else {
                let Some(fallback) = resolve_fallback_checkout(
                    claim_runtime,
                    principal,
                    &project,
                    &workspace_subdir,
                )
                .await
                else {
                    return Ok(());
                };
                fallback
            }
        }
        CheckoutResolution::FallbackProject {
            project,
            workspace_subdir,
        } => {
            let Some(fallback) =
                resolve_fallback_checkout(claim_runtime, principal, &project, &workspace_subdir)
                    .await
            else {
                return Ok(());
            };
            fallback
        }
    };

    task::spawn_blocking(move || verify_checkout_git_clean(task_id, &checkout_dir))
        .await
        .map_err(ToolCallError::StorageJoin)?
        .map_err(ToolCallError::ReviewGit)
}

async fn load_checkout_resolution(
    claim_runtime: &ClaimRuntime,
    principal: &McpPrincipal,
    task_id: TaskId,
) -> Result<CheckoutResolution, ToolCallError> {
    let store = Arc::clone(claim_runtime.store());
    let principal = principal.clone();

    run_store(move || {
        let Some(task) = store.get_task(task_id)? else {
            return Ok(CheckoutResolution::Skip);
        };
        if task.project_id != principal.project_id || !principal.allows_track(task.track) {
            return Ok(CheckoutResolution::Skip);
        }
        if principal.scoped_task_id.is_some()
            && !is_task_authorized_in_store(&store, task_id, &principal)?
        {
            return Ok(CheckoutResolution::Skip);
        }
        if task.status == TaskStatus::InReview || task.paused_by_parent {
            return Ok(CheckoutResolution::Skip);
        }
        let transition_allowed = if task.parent_task_id.is_some() {
            principal.allows_subtask_status_transition(task.status, TaskStatus::InReview)
        } else {
            principal.allows_status_transition(task.status, TaskStatus::InReview)
        };
        if !transition_allowed {
            return Ok(CheckoutResolution::Skip);
        }

        let claim = match store
            .get_task_claim(task_id)?
            .filter(|candidate| candidate.project_id == principal.project_id)
        {
            Some(found) => Some(found),
            None => match task.parent_task_id {
                Some(parent_id) => store
                    .get_task_claim(parent_id)?
                    .filter(|candidate| candidate.project_id == principal.project_id),
                None => None,
            },
        };
        if let Some(active_claim) = claim {
            return match active_claim.isolation_mode {
                ClaimIsolationMode::ReadOnly => Ok(CheckoutResolution::Skip),
                ClaimIsolationMode::Worktree | ClaimIsolationMode::InTree => Ok(
                    CheckoutResolution::ActiveClaim(active_claim.canonical_path.map(PathBuf::from)),
                ),
            };
        }

        let Some(project) = store.get_project(&principal.project_id)? else {
            return Ok(CheckoutResolution::Skip);
        };
        let workspace_subdir = match principal.sub {
            McpSubject::Subagent(sid) => store
                .get_subagent(sid)?
                .filter(|run| run.project_id == principal.project_id)
                .and_then(|run| normalize_workspace_subdir(&run.workspace_subdir).ok())
                .unwrap_or_default(),
            _ => String::new(),
        };

        let task_checkout = match store
            .get_task_checkout(task_id)?
            .filter(|candidate| candidate.project_id == principal.project_id)
        {
            Some(found) => Some(found),
            None => match task.parent_task_id {
                Some(parent_id) => store
                    .get_task_checkout(parent_id)?
                    .filter(|candidate| candidate.project_id == principal.project_id),
                None => None,
            },
        };
        if let Some(checkout) = task_checkout
            && let Some(worktree) = store.get_worktree(&checkout.worktree_id)?
        {
            return Ok(CheckoutResolution::TaskCheckout {
                path: PathBuf::from(worktree.path),
                project,
                workspace_subdir,
            });
        }

        Ok(CheckoutResolution::FallbackProject {
            project,
            workspace_subdir,
        })
    })
    .await
}

async fn resolve_fallback_checkout(
    claim_runtime: &ClaimRuntime,
    principal: &McpPrincipal,
    project: &Project,
    workspace_subdir: &str,
) -> Option<PathBuf> {
    let checkout_ctx = resolve_project_checkout_context(claim_runtime, &principal.sub, project)
        .await
        .ok()?;
    let candidate = if workspace_subdir.is_empty() {
        checkout_ctx.caller_host_root
    } else {
        checkout_ctx.caller_host_root.join(workspace_subdir)
    };
    candidate.is_dir().then_some(candidate)
}

fn verify_checkout_git_clean(task_id: TaskId, checkout_dir: &Path) -> Result<(), ReviewGitError> {
    let Some(toplevel) = resolve_git_worktree_root(task_id, checkout_dir)? else {
        return Ok(());
    };
    let status_out = run_git_readonly_raw(
        &toplevel,
        SessionGitOperation::Status,
        MAX_STATUS_BYTES,
        |cmd| cmd.args(["status", "--porcelain=v1", "-z", "--untracked-files=normal"]),
    )
    .map_err(|source| ReviewGitError::GitInspect { task_id, source })?;

    if !status_out.status.success() {
        let stderr = String::from_utf8_lossy(&status_out.stderr);
        let source =
            if status_out.status.code() == Some(128) && is_dubious_ownership_stderr(&stderr) {
                SessionGitError::DubiousOwnership
            } else {
                SessionGitError::GitCommandFailed {
                    operation: SessionGitOperation::Status,
                    status: status_out.status.code(),
                    stderr: extract_concise_git_error(&status_out),
                }
            };
        return Err(ReviewGitError::GitInspect { task_id, source });
    }

    let summary = parse_porcelain_v1_z(&status_out.stdout);
    if summary.dirty_count == 0 {
        return Ok(());
    }
    Err(ReviewGitError::DirtyCheckout {
        task_id,
        dirty_count: summary.dirty_count,
        sample_paths: summary.sample_paths,
    })
}

fn resolve_git_worktree_root(
    task_id: TaskId,
    checkout_dir: &Path,
) -> Result<Option<PathBuf>, ReviewGitError> {
    let output = run_git_readonly_raw(
        checkout_dir,
        SessionGitOperation::RevParse,
        MAX_SMALL_OUTPUT_BYTES,
        |cmd| cmd.args(["rev-parse", "--is-inside-work-tree", "--show-toplevel"]),
    )
    .map_err(|source| ReviewGitError::GitInspect { task_id, source })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if output.status.code() == Some(128) && is_dubious_ownership_stderr(&stderr) {
            return Err(ReviewGitError::GitInspect {
                task_id,
                source: SessionGitError::DubiousOwnership,
            });
        }
        let lower = stderr.to_ascii_lowercase();
        if lower.contains("not a git repository") {
            return Ok(None);
        }
        if lower.contains("must be run in a work tree") {
            return Err(ReviewGitError::BareGitRepository { task_id });
        }
        return Err(ReviewGitError::GitInspect {
            task_id,
            source: SessionGitError::GitCommandFailed {
                operation: SessionGitOperation::RevParse,
                status: output.status.code(),
                stderr: extract_concise_git_error(&output),
            },
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut lines = stdout.lines();
    let inside = lines.next().map_or("", str::trim);
    let raw_toplevel = lines.next().map_or("", str::trim);
    if inside != "true" || raw_toplevel.is_empty() {
        return Err(ReviewGitError::BareGitRepository { task_id });
    }
    let toplevel_path = Path::new(raw_toplevel);
    let resolved = if toplevel_path.is_absolute() {
        toplevel_path.to_path_buf()
    } else {
        checkout_dir.join(toplevel_path)
    };
    Ok(Some(fs::canonicalize(&resolved).unwrap_or(resolved)))
}

pub(super) struct DirtyStatusSummary {
    pub(super) dirty_count: usize,
    pub(super) sample_paths: Vec<String>,
}

pub(super) fn parse_porcelain_v1_z(bytes: &[u8]) -> DirtyStatusSummary {
    let mut dirty_count = 0_usize;
    let mut sample_paths = Vec::new();
    let mut tokens = bytes.split(|&byte| byte == 0);

    while let Some(record) = tokens.next() {
        if record.is_empty() {
            continue;
        }
        if record.len() < 4 || record[2] != b' ' {
            dirty_count += 1;
            if sample_paths.len() < SAMPLE_DIRTY_PATHS_LIMIT {
                sample_paths.push(String::from_utf8_lossy(record).into_owned());
            }
            continue;
        }
        let x = record[0];
        let y = record[1];
        if x == b'!' && y == b'!' {
            continue;
        }
        let path = String::from_utf8_lossy(&record[3..]).into_owned();
        let has_orig_path = matches!(x, b'R' | b'C') || matches!(y, b'R' | b'C');
        let orig_path = if has_orig_path {
            tokens
                .next()
                .filter(|slice| !slice.is_empty())
                .map(|slice| String::from_utf8_lossy(slice).into_owned())
        } else {
            None
        };

        dirty_count += 1;
        if sample_paths.len() < SAMPLE_DIRTY_PATHS_LIMIT {
            let entry = match orig_path {
                Some(orig) => format!("{orig} -> {path}"),
                None => path,
            };
            sample_paths.push(entry);
        }
    }

    DirtyStatusSummary {
        dirty_count,
        sample_paths,
    }
}
