// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use beamshift_core::board::{BoardStore, FieldPatch, TaskId, TaskStatus};
use beamshift_core::mcp_auth::{McpPermission, McpPrincipal, McpSubject};
use beamshift_core::project::{Project, ProjectStore};
use beamshift_core::subagent::{
    SubagentStore, SubagentValidationError, normalize_workspace_subdir,
};
use beamshift_core::task_checkout::TaskCheckoutStore;
use beamshift_core::task_claim::ClaimIsolationMode;
use beamshift_core::worktree::WorktreeStore;
use tokio::task;

use crate::code_review::diff::{DiffInspectError, check_inside_work_tree};
use crate::code_review::git_safety::{open_confined_workspace_chain, resolve_confined_git_repo};
use crate::git_hardening::is_dubious_ownership_stderr;
use crate::session_git::{
    MAX_STATUS_BYTES, SessionGitError, SessionGitOperation, extract_concise_git_error,
    run_git_readonly_raw,
};
use crate::task_claims::{ClaimPathError, ClaimRuntime, resolve_project_checkout_context};
use crate::workspace_vcs::repo_worktrees::{
    has_repo_worktree_metadata_file, read_repo_worktree_metadata,
};
use crate::workspace_vcs::scan::{DirtyScanOptions, ScanCapReason, scan_dirty_repos_sync};
use crate::workspace_vcs::{WorkspaceVcsTopology, inspect_workspace_topology_sync};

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
    MissingCheckoutDir {
        task_id: TaskId,
    },
    SubagentNotFound {
        task_id: TaskId,
    },
    InvalidWorkspaceSubdir {
        task_id: TaskId,
        source: SubagentValidationError,
    },
    CheckoutUnavailable {
        task_id: TaskId,
        source: Box<ClaimPathError>,
    },
    UnsafeGitCheckout {
        task_id: TaskId,
        source: Box<DiffInspectError>,
    },
    BareGitRepository {
        task_id: TaskId,
    },
    GitInspect {
        task_id: TaskId,
        source: SessionGitError,
    },
    MultiRepoVerificationFailed {
        task_id: TaskId,
        reason: String,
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
                if sample_paths.is_empty() {
                    write!(
                        formatter,
                        "Cannot move task #{task_id} to 'in_review': its Git checkout has {dirty_count} uncommitted {plural}. Commit or clean up all uncommitted changes before moving the task to 'in_review'."
                    )
                } else {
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
            }
            Self::MissingCheckoutDir { task_id } => write!(
                formatter,
                "Cannot move task #{task_id} to 'in_review': its checkout directory does not exist on disk."
            ),
            Self::SubagentNotFound { task_id } => write!(
                formatter,
                "Cannot move task #{task_id} to 'in_review': caller subagent record was not found."
            ),
            Self::InvalidWorkspaceSubdir { task_id, source } => write!(
                formatter,
                "Cannot move task #{task_id} to 'in_review': invalid workspace subdirectory ({source})."
            ),
            Self::CheckoutUnavailable { task_id, source } => write!(
                formatter,
                "Cannot move task #{task_id} to 'in_review': failed to resolve checkout path ({source})."
            ),
            Self::UnsafeGitCheckout { task_id, source } => write!(
                formatter,
                "Cannot move task #{task_id} to 'in_review': Git checkout failed safety confinement ({source})."
            ),
            Self::BareGitRepository { task_id } => write!(
                formatter,
                "Cannot move task #{task_id} to 'in_review': its Git checkout is not a working tree."
            ),
            Self::GitInspect { task_id, source } => write!(
                formatter,
                "Cannot move task #{task_id} to 'in_review': failed to verify Git checkout cleanliness ({source})."
            ),
            Self::MultiRepoVerificationFailed { task_id, reason } => write!(
                formatter,
                "Cannot move task #{task_id} to 'in_review': could not verify all repositories are clean ({reason}). Resolve repository errors or narrow scope before moving to 'in_review'."
            ),
        }
    }
}

impl Error for ReviewGitError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidWorkspaceSubdir { source, .. } => Some(source),
            Self::CheckoutUnavailable { source, .. } => Some(source.as_ref()),
            Self::UnsafeGitCheckout { source, .. } => Some(source.as_ref()),
            Self::GitInspect { source, .. } => Some(source),
            Self::DirtyCheckout { .. }
            | Self::MissingCheckoutDir { .. }
            | Self::SubagentNotFound { .. }
            | Self::BareGitRepository { .. }
            | Self::MultiRepoVerificationFailed { .. } => None,
        }
    }
}

enum CheckoutResolution {
    Skip,
    Invalid(ReviewGitError),
    ExplicitRoot(Option<PathBuf>),
    FallbackProject {
        project: Project,
        workspace_subdir: String,
    },
}

pub(super) async fn ensure_clean_git_for_in_review(
    claim_runtime: &ClaimRuntime,
    principal: &McpPrincipal,
    task_id: TaskId,
    parent_task_patch: FieldPatch<TaskId>,
) -> Result<(), ToolCallError> {
    let resolution =
        load_checkout_resolution(claim_runtime, principal, task_id, parent_task_patch).await?;
    let (checkout_root, workspace_subdir) = match resolution {
        CheckoutResolution::Skip => return Ok(()),
        CheckoutResolution::Invalid(err) => return Err(ToolCallError::ReviewGit(err)),
        CheckoutResolution::ExplicitRoot(Some(path)) if path.is_dir() => (path, String::new()),
        CheckoutResolution::ExplicitRoot(_) => {
            return Err(ToolCallError::ReviewGit(
                ReviewGitError::MissingCheckoutDir { task_id },
            ));
        }
        CheckoutResolution::FallbackProject {
            project,
            workspace_subdir,
        } => {
            let checkout_ctx =
                resolve_project_checkout_context(claim_runtime, &principal.sub, &project)
                    .await
                    .map_err(|err| {
                        ToolCallError::ReviewGit(ReviewGitError::CheckoutUnavailable {
                            task_id,
                            source: Box::new(err),
                        })
                    })?;
            let target_dir = if workspace_subdir.is_empty() {
                checkout_ctx.caller_host_root.clone()
            } else {
                checkout_ctx.caller_host_root.join(&workspace_subdir)
            };
            if !target_dir.is_dir() {
                return Err(ToolCallError::ReviewGit(
                    ReviewGitError::MissingCheckoutDir { task_id },
                ));
            }
            (checkout_ctx.caller_host_root, workspace_subdir)
        }
    };

    let include_paths = principal.has_permission(McpPermission::GitRead);
    task::spawn_blocking(move || {
        verify_checkout_git_clean(task_id, &checkout_root, &workspace_subdir, include_paths)
    })
    .await
    .map_err(ToolCallError::StorageJoin)?
    .map_err(ToolCallError::ReviewGit)
}

async fn load_checkout_resolution(
    claim_runtime: &ClaimRuntime,
    principal: &McpPrincipal,
    task_id: TaskId,
    parent_task_patch: FieldPatch<TaskId>,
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
        let effective_parent_id = match parent_task_patch {
            FieldPatch::Unchanged => task.parent_task_id,
            FieldPatch::Clear => None,
            FieldPatch::Set(new_parent) => Some(new_parent),
        };
        let transition_allowed = if effective_parent_id.is_some() {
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
            None => match effective_parent_id {
                Some(parent_id) => store
                    .get_task_claim(parent_id)?
                    .filter(|candidate| candidate.project_id == principal.project_id),
                None => None,
            },
        };
        if let Some(active_claim) = claim {
            return match active_claim.isolation_mode {
                ClaimIsolationMode::ReadOnly => Ok(CheckoutResolution::Skip),
                ClaimIsolationMode::Worktree | ClaimIsolationMode::InTree => {
                    Ok(CheckoutResolution::ExplicitRoot(
                        active_claim.canonical_path.map(PathBuf::from),
                    ))
                }
            };
        }

        let task_checkout = match store
            .get_task_checkout(task_id)?
            .filter(|candidate| candidate.project_id == principal.project_id)
        {
            Some(found) => Some(found),
            None => match effective_parent_id {
                Some(parent_id) => store
                    .get_task_checkout(parent_id)?
                    .filter(|candidate| candidate.project_id == principal.project_id),
                None => None,
            },
        };
        if let Some(checkout) = task_checkout {
            let path = store
                .get_worktree(&checkout.worktree_id)?
                .map(|worktree| PathBuf::from(worktree.path));
            return Ok(CheckoutResolution::ExplicitRoot(path));
        }

        let Some(project) = store.get_project(&principal.project_id)? else {
            return Ok(CheckoutResolution::Skip);
        };
        let workspace_subdir = match resolve_caller_workspace_subdir(&store, &principal, task_id)? {
            Ok(normalized) => normalized,
            Err(err) => return Ok(CheckoutResolution::Invalid(err)),
        };

        Ok(CheckoutResolution::FallbackProject {
            project,
            workspace_subdir,
        })
    })
    .await
}

fn resolve_caller_workspace_subdir(
    store: &beamshift_store::SqliteStore,
    principal: &McpPrincipal,
    task_id: TaskId,
) -> Result<Result<String, ReviewGitError>, beamshift_store::StoreError> {
    let McpSubject::Subagent(sid) = principal.sub else {
        return Ok(Ok(String::new()));
    };
    let Some(run) = store
        .get_subagent(sid)?
        .filter(|run| run.project_id == principal.project_id)
    else {
        return Ok(Err(ReviewGitError::SubagentNotFound { task_id }));
    };
    Ok(normalize_workspace_subdir(&run.workspace_subdir)
        .map_err(|source| ReviewGitError::InvalidWorkspaceSubdir { task_id, source }))
}

fn verify_checkout_git_clean(
    task_id: TaskId,
    checkout_root: &Path,
    workspace_subdir: &str,
    include_paths: bool,
) -> Result<(), ReviewGitError> {
    let chain =
        open_confined_workspace_chain(checkout_root, workspace_subdir).map_err(|source| {
            ReviewGitError::UnsafeGitCheckout {
                task_id,
                source: Box::new(source),
            }
        })?;
    let Some(resolved) = resolve_confined_git_repo(chain, workspace_subdir).map_err(|source| {
        ReviewGitError::UnsafeGitCheckout {
            task_id,
            source: Box::new(source),
        }
    })?
    else {
        return verify_non_single_git_checkout_clean(
            task_id,
            checkout_root,
            workspace_subdir,
            include_paths,
        );
    };
    let inside = check_inside_work_tree(resolved.git_root_dir.as_path()).map_err(|source| {
        ReviewGitError::UnsafeGitCheckout {
            task_id,
            source: Box::new(source),
        }
    })?;
    if !inside {
        return Err(ReviewGitError::BareGitRepository { task_id });
    }

    let status_out = run_git_readonly_raw(
        resolved.git_root_dir.as_path(),
        SessionGitOperation::Status,
        MAX_STATUS_BYTES,
        |cmd| {
            cmd.args([
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=normal",
                "--ignore-submodules=dirty",
            ])
        },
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
    let sample_paths = if include_paths {
        summary.sample_paths
    } else {
        Vec::new()
    };
    Err(ReviewGitError::DirtyCheckout {
        task_id,
        dirty_count: summary.dirty_count,
        sample_paths,
    })
}

fn verify_non_single_git_checkout_clean(
    task_id: TaskId,
    checkout_root: &Path,
    workspace_subdir: &str,
    include_paths: bool,
) -> Result<(), ReviewGitError> {
    let repo_paths = collect_non_single_git_repo_paths(task_id, checkout_root, workspace_subdir)?;
    if repo_paths.is_empty() {
        return Ok(());
    }

    let scan = scan_dirty_repos_sync(checkout_root, &repo_paths, DirtyScanOptions::default());
    if !scan.dirty_repos.is_empty() {
        let mut dirty_count = 0_usize;
        let mut sample_paths = Vec::new();
        for dirty in &scan.dirty_repos {
            dirty_count = dirty_count.saturating_add(dirty.total_dirty_entries);
            if include_paths {
                for entry in &dirty.status_lines {
                    if sample_paths.len() >= SAMPLE_DIRTY_PATHS_LIMIT {
                        break;
                    }
                    let file_part = entry.get(3..).map_or_else(|| entry.trim(), str::trim);
                    sample_paths.push(format!("{}/{file_part}", dirty.rel_path));
                }
            }
        }
        return Err(ReviewGitError::DirtyCheckout {
            task_id,
            dirty_count,
            sample_paths,
        });
    }
    if !scan.failed_repos.is_empty() {
        let preview: Vec<String> = scan
            .failed_repos
            .iter()
            .take(3)
            .map(|failed| {
                if include_paths {
                    format!("{} ({})", failed.rel_path, failed.reason)
                } else {
                    failed.reason.clone()
                }
            })
            .collect();
        return Err(ReviewGitError::MultiRepoVerificationFailed {
            task_id,
            reason: format!(
                "{} repositories failed status verification ({})",
                scan.failed_repos.len(),
                preview.join(", ")
            ),
        });
    }
    if scan.capped {
        let reason = scan.cap_reason.map_or("scan-limit", ScanCapReason::as_str);
        return Err(ReviewGitError::MultiRepoVerificationFailed {
            task_id,
            reason: format!(
                "only scanned {}/{} repositories before hitting {reason}",
                scan.scanned_repos, scan.total_repos
            ),
        });
    }
    Ok(())
}

fn collect_non_single_git_repo_paths(
    task_id: TaskId,
    checkout_root: &Path,
    workspace_subdir: &str,
) -> Result<Vec<String>, ReviewGitError> {
    let topology = inspect_workspace_topology_sync(checkout_root);
    match topology.as_ref() {
        WorkspaceVcsTopology::SingleGit | WorkspaceVcsTopology::PlainDirectory => Ok(Vec::new()),
        WorkspaceVcsTopology::RepoManifest {
            parse_error: Some(err),
            ..
        } => Err(ReviewGitError::MultiRepoVerificationFailed {
            task_id,
            reason: format!("failed to parse .repo manifest: {err}"),
        }),
        WorkspaceVcsTopology::RepoManifest {
            parse_error: None, ..
        } => {
            if has_repo_worktree_metadata_file(checkout_root) {
                let Some(meta) = read_repo_worktree_metadata(checkout_root) else {
                    return Err(ReviewGitError::MultiRepoVerificationFailed {
                        task_id,
                        reason: String::from("invalid or unreadable .repo worktree metadata"),
                    });
                };
                Ok(meta
                    .materialized_repos
                    .into_iter()
                    .filter(|rel| repo_matches_subdir(rel, workspace_subdir))
                    .collect())
            } else {
                Ok(topology
                    .repos_under_prefix(workspace_subdir)
                    .into_iter()
                    .map(|entry| entry.rel_path.clone())
                    .collect())
            }
        }
        WorkspaceVcsTopology::MultiGit { truncated, .. } => {
            if *truncated {
                return Err(ReviewGitError::MultiRepoVerificationFailed {
                    task_id,
                    reason: String::from("nested Git repository discovery was truncated"),
                });
            }
            Ok(topology
                .repos_under_prefix(workspace_subdir)
                .into_iter()
                .map(|entry| entry.rel_path.clone())
                .collect())
        }
    }
}

fn repo_matches_subdir(rel_path: &str, workspace_subdir: &str) -> bool {
    let trimmed = workspace_subdir.trim().trim_matches('/');
    if trimmed.is_empty() {
        return true;
    }
    rel_path == trimmed
        || rel_path
            .strip_prefix(trimmed)
            .is_some_and(|rest| rest.starts_with('/'))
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
