// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::os::unix::fs::symlink;
use std::path::{Component, Path, PathBuf};

use tracing::warn;

use crate::git_hardening::{
    CapturedGitOutput, ConfigInspectTarget, GitExecLimits, HardenedGitExecError, HardeningProfile,
    MAX_REPO_STDOUT_BYTES, MAX_STDERR_BYTES, OFFLINE_GIT_TIMEOUT, run_hardened_git_command,
};
use crate::git_repos::{GitOperation, GitRepoError};
use crate::private_files::{self, PreviousAccess};

use super::repo_manifest_fs::normalize_repo_rel_path;
use super::{WorkspaceRepoEntry, open_confined_repo_dir};

pub(super) const WORKTREE_MANIFEST_FILENAME: &str = "beamshift-worktree.xml";
pub(super) const WORKTREE_META_FILENAME: &str = "beamshift-worktree.json";
const AUTO_MATERIALIZE_MAX_REPOS: usize = 16;

pub(super) enum ConfinedWorktreeCheckout {
    Present(PathBuf),
    Missing(PathBuf),
    Escaped,
}

pub(super) fn resolve_confined_worktree_checkout(
    canonical_wt: &Path,
    raw_rel_path: &str,
) -> ConfinedWorktreeCheckout {
    let Ok(normalized) = normalize_repo_rel_path(raw_rel_path) else {
        return ConfinedWorktreeCheckout::Escaped;
    };
    let candidate = canonical_wt.join(&normalized);
    match fs::symlink_metadata(&candidate) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if has_symlink_ancestor_within(canonical_wt, &normalized) {
                ConfinedWorktreeCheckout::Escaped
            } else {
                ConfinedWorktreeCheckout::Missing(candidate)
            }
        }
        Err(_) => ConfinedWorktreeCheckout::Escaped,
        Ok(_) => {
            let Some(confined) = open_confined_repo_dir(canonical_wt, &normalized) else {
                return ConfinedWorktreeCheckout::Escaped;
            };
            let resolved = confined.as_path().to_path_buf();
            if resolved.starts_with(canonical_wt) && resolved != canonical_wt {
                ConfinedWorktreeCheckout::Present(resolved)
            } else {
                ConfinedWorktreeCheckout::Escaped
            }
        }
    }
}

fn has_symlink_ancestor_within(canonical_wt: &Path, normalized_rel: &str) -> bool {
    let mut acc = canonical_wt.to_path_buf();
    for seg in normalized_rel.split('/').filter(|s| !s.is_empty()) {
        acc.push(seg);
        match fs::symlink_metadata(&acc) {
            Ok(meta) if meta.file_type().is_symlink() => return true,
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => return false,
            Err(_) => return true,
        }
    }
    false
}

pub(super) fn setup_repo_worktree_layout(
    canonical_primary: &Path,
    wt_path: &Path,
) -> Result<(), GitRepoError> {
    let wt_repo_dir = wt_path.join(".repo");
    let wt_local_manifests = wt_repo_dir.join("local_manifests");
    fs::create_dir_all(&wt_local_manifests).map_err(|source| GitRepoError::PrepareDirectory {
        path: wt_local_manifests.clone(),
        source,
    })?;

    let primary_repo = canonical_primary.join(".repo");
    for shared_name in ["manifests", "manifest.xml", "projects", "project-objects"] {
        let src = primary_repo.join(shared_name);
        if fs::symlink_metadata(&src).is_ok() {
            let dst = wt_repo_dir.join(shared_name);
            symlink(&src, &dst)
                .map_err(|source| GitRepoError::PrepareDirectory { path: dst, source })?;
        }
    }

    let primary_local = primary_repo.join("local_manifests");
    if let Ok(read_dir) = fs::read_dir(&primary_local) {
        for entry in read_dir.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            let is_xml = Path::new(name_str)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("xml"));
            if !is_xml || name_str == WORKTREE_MANIFEST_FILENAME {
                continue;
            }
            let src = primary_local.join(name_str);
            let dst = wt_local_manifests.join(name_str);
            if let Err(err) = symlink(&src, &dst) {
                warn!(
                    src = %src.display(),
                    dst = %dst.display(),
                    %err,
                    "failed to link primary local manifest into worktree"
                );
            }
        }
    }
    Ok(())
}

pub(super) fn resolve_confined_repo_project_git_dir(
    canonical_primary_root: &Path,
    rel_path: &str,
) -> Option<PathBuf> {
    let projects_git = canonical_primary_root
        .join(".repo")
        .join("projects")
        .join(format!("{rel_path}.git"));
    if let Ok(canonical_git) = fs::canonicalize(&projects_git)
        && canonical_git.is_dir()
        && canonical_git.starts_with(canonical_primary_root)
    {
        return Some(canonical_git);
    }

    let checkout_dot_git = canonical_primary_root.join(rel_path).join(".git");
    let meta = fs::symlink_metadata(&checkout_dot_git).ok()?;
    if meta.file_type().is_symlink() || meta.is_dir() {
        let canonical_git = fs::canonicalize(&checkout_dot_git).ok()?;
        if canonical_git.is_dir() && canonical_git.starts_with(canonical_primary_root) {
            return Some(canonical_git);
        }
    } else if meta.file_type().is_file() {
        let raw = fs::read_to_string(&checkout_dot_git).ok()?;
        let target = raw
            .lines()
            .next()
            .and_then(|line| line.strip_prefix("gitdir:"))
            .map(str::trim)?;
        let joined = if Path::new(target).is_absolute() {
            PathBuf::from(target)
        } else {
            canonical_primary_root.join(rel_path).join(target)
        };
        let canonical_git = fs::canonicalize(&joined).ok()?;
        if canonical_git.is_dir() && canonical_git.starts_with(canonical_primary_root) {
            return Some(canonical_git);
        }
    }
    None
}

pub(super) fn write_worktree_local_manifest(
    wt_path: &Path,
    branch: &str,
    entries: &[&WorkspaceRepoEntry],
) -> Result<(), GitRepoError> {
    let mut xml = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<manifest>\n");
    for entry in entries {
        let name = entry.name.as_deref().unwrap_or(&entry.rel_path);
        xml.push_str("  <extend-project name=\"");
        xml.push_str(&escape_xml_attr(name));
        xml.push_str("\" path=\"");
        xml.push_str(&escape_xml_attr(&entry.rel_path));
        xml.push_str("\" revision=\"refs/heads/");
        xml.push_str(&escape_xml_attr(branch));
        xml.push_str("\" />\n");
    }
    xml.push_str("</manifest>\n");
    let manifest_path = wt_path
        .join(".repo")
        .join("local_manifests")
        .join(WORKTREE_MANIFEST_FILENAME);
    fs::write(&manifest_path, xml).map_err(|source| GitRepoError::PrepareDirectory {
        path: manifest_path,
        source,
    })
}

pub(super) fn add_linked_repo_worktree(
    repo_git_dir: &Path,
    target_checkout: &Path,
    branch: &str,
) -> Result<bool, GitRepoError> {
    let ref_name = format!("refs/heads/{branch}");
    let show_ref = run_offline_git(repo_git_dir, GitOperation::ShowRef, |cmd| {
        cmd.arg("--git-dir")
            .arg(repo_git_dir)
            .args(["show-ref", "--verify", "--quiet", &ref_name])
    })?;
    let branch_exists = show_ref.status.success();

    let output = if branch_exists {
        run_offline_git(repo_git_dir, GitOperation::WorktreeAdd, |cmd| {
            cmd.arg("--git-dir")
                .arg(repo_git_dir)
                .args(["worktree", "add", "--"])
                .arg(target_checkout)
                .arg(branch)
        })?
    } else {
        run_offline_git(repo_git_dir, GitOperation::WorktreeAdd, |cmd| {
            cmd.arg("--git-dir")
                .arg(repo_git_dir)
                .args(["worktree", "add", "-b", branch, "--"])
                .arg(target_checkout)
                .arg("HEAD")
        })?
    };

    if !output.status.success() {
        return Err(GitRepoError::GitCommandFailed {
            operation: GitOperation::WorktreeAdd,
            status: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }
    Ok(!branch_exists)
}

pub(super) fn remove_linked_repo_worktree(
    repo_git_dir: &Path,
    target_checkout: &Path,
    force: bool,
) -> Result<(), GitRepoError> {
    if target_checkout.exists() {
        let output = run_offline_git(repo_git_dir, GitOperation::WorktreeRemove, |cmd| {
            let builder = cmd
                .arg("--git-dir")
                .arg(repo_git_dir)
                .args(["worktree", "remove"]);
            let builder = if force {
                builder.arg("--force")
            } else {
                builder
            };
            builder.arg("--").arg(target_checkout)
        })?;
        if !output.status.success() && !force {
            return Err(GitRepoError::GitCommandFailed {
                operation: GitOperation::WorktreeRemove,
                status: output.status.code(),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            });
        }
    }
    let prune = run_offline_git(repo_git_dir, GitOperation::WorktreePrune, |cmd| {
        cmd.arg("--git-dir")
            .arg(repo_git_dir)
            .args(["worktree", "prune"])
    });
    if let Err(err) = prune {
        warn!(repo = %repo_git_dir.display(), %err, "failed to prune .repo worktree");
    }
    Ok(())
}

pub(super) fn rollback_materialized_repos(
    wt_path: &Path,
    materialized: &[(WorkspaceRepoEntry, PathBuf)],
) {
    for (entry, repo_git_dir) in materialized {
        let checkout = wt_path.join(&entry.rel_path);
        if let Err(err) = remove_linked_repo_worktree(repo_git_dir, &checkout, true) {
            warn!(
                path = %checkout.display(),
                %err,
                "failed to roll back materialized .repo worktree"
            );
        }
    }
}

pub(super) fn is_checkout_dirty(checkout_dir: &Path) -> bool {
    match run_hardened_git_command(
        ConfigInspectTarget::WorkTreeDir(checkout_dir),
        HardeningProfile::Offline,
        &[],
        GitExecLimits {
            max_stdout_bytes: MAX_REPO_STDOUT_BYTES,
            max_stderr_bytes: MAX_STDERR_BYTES,
            allow_stdout_truncation: true,
            timeout: OFFLINE_GIT_TIMEOUT,
        },
        |cmd| {
            cmd.arg("-C")
                .arg(checkout_dir)
                .args(["status", "--porcelain"])
        },
    ) {
        Ok(output) if output.status.success() => !output.stdout.is_empty(),
        Ok(_) | Err(_) => true,
    }
}

pub(super) fn prepare_private_subdir(parent: &Path, name: &str) -> Result<PathBuf, GitRepoError> {
    let dir = parent.join(name);
    match private_files::create_private_dir(&dir) {
        Ok(PreviousAccess::OwnerOnly | PreviousAccess::Shared { .. }) => Ok(dir),
        Err(source) => Err(GitRepoError::PrepareDirectory { path: dir, source }),
    }
}

pub(super) fn validate_single_segment(value: &str, kind: &'static str) -> Result<(), GitRepoError> {
    if value.is_empty() || value.starts_with('-') {
        return Err(GitRepoError::InvalidIdentifier { kind });
    }
    let mut components = Path::new(value).components();
    let valid = matches!(components.next(), Some(Component::Normal(_)))
        && components.next().is_none()
        && !value.contains(['/', '\\', '\0']);
    if !valid {
        return Err(GitRepoError::InvalidIdentifier { kind });
    }
    Ok(())
}

pub(super) fn cleanup_dir_best_effort(path: &Path) {
    if path.exists()
        && let Err(err) = fs::remove_dir_all(path)
    {
        warn!(path = %path.display(), %err, "failed to clean up partial .repo worktree directory");
    }
}

fn run_offline_git(
    git_dir: &Path,
    operation: GitOperation,
    configure: impl FnOnce(&mut std::process::Command) -> &mut std::process::Command,
) -> Result<CapturedGitOutput, GitRepoError> {
    run_hardened_git_command(
        ConfigInspectTarget::GitDir(git_dir),
        HardeningProfile::Offline,
        &[],
        GitExecLimits {
            max_stdout_bytes: MAX_REPO_STDOUT_BYTES,
            max_stderr_bytes: MAX_STDERR_BYTES,
            allow_stdout_truncation: false,
            timeout: OFFLINE_GIT_TIMEOUT,
        },
        configure,
    )
    .map_err(|err| map_hardened_error(operation, err))
}

fn map_hardened_error(operation: GitOperation, err: HardenedGitExecError) -> GitRepoError {
    match err {
        HardenedGitExecError::UnsafeConfigFile { path } => GitRepoError::UnsafeConfigFile { path },
        HardenedGitExecError::ConfigInspectFailed { status, stderr } => {
            GitRepoError::ConfigInspectionFailed {
                operation,
                status,
                stderr,
            }
        }
        HardenedGitExecError::DubiousOwnership => GitRepoError::ConfigInspectionFailed {
            operation,
            status: Some(128),
            stderr: String::from("dubious ownership"),
        },
        HardenedGitExecError::OutputTooLarge => GitRepoError::OutputTooLarge { operation },
        HardenedGitExecError::TimedOut { timeout } => GitRepoError::TimedOut { operation, timeout },
        HardenedGitExecError::Cancelled => GitRepoError::Cancelled { operation },
        HardenedGitExecError::Spawn(source) => GitRepoError::SpawnGit { operation, source },
        HardenedGitExecError::ReadOutput(source) => {
            GitRepoError::ReadGitOutput { operation, source }
        }
    }
}

fn escape_xml_attr(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

pub(super) fn write_worktree_metadata_json(
    wt_path: &Path,
    meta: &super::repo_worktrees::RepoWorktreeMetadata,
) -> Result<(), GitRepoError> {
    let meta_path = wt_path.join(".repo").join(WORKTREE_META_FILENAME);
    let json =
        serde_json::to_string_pretty(meta).map_err(|err| GitRepoError::PrepareDirectory {
            path: meta_path.clone(),
            source: io::Error::new(io::ErrorKind::InvalidData, err),
        })?;
    fs::write(&meta_path, json).map_err(|source| GitRepoError::PrepareDirectory {
        path: meta_path,
        source,
    })
}

pub(super) fn resolve_requested_manifest_repos(
    canonical_primary: &Path,
    manifest_repos: &[WorkspaceRepoEntry],
    requested_repos: &[String],
) -> Result<Vec<WorkspaceRepoEntry>, GitRepoError> {
    if requested_repos.is_empty() {
        if manifest_repos.len() <= AUTO_MATERIALIZE_MAX_REPOS {
            let auto_selected: Vec<WorkspaceRepoEntry> = manifest_repos
                .iter()
                .filter(|entry| {
                    resolve_confined_repo_project_git_dir(canonical_primary, &entry.rel_path)
                        .is_some()
                })
                .cloned()
                .collect();
            return Ok(auto_selected);
        }
        return Ok(Vec::new());
    }

    let mut seen = BTreeSet::new();
    let mut selected = Vec::with_capacity(requested_repos.len());
    for raw in requested_repos {
        let trimmed = raw.trim().trim_matches('/');
        if trimmed.is_empty() {
            continue;
        }
        let Some(entry) = manifest_repos.iter().find(|r| r.rel_path == trimmed) else {
            return Err(GitRepoError::InvalidIdentifier {
                kind: "manifest repository path",
            });
        };
        if seen.insert(entry.rel_path.clone()) {
            selected.push(entry.clone());
        }
    }
    Ok(selected)
}
