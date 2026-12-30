// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::path::Path;

use beamshift_core::board::BoardStore;
use beamshift_core::ledger::ConversationId;
use beamshift_core::mcp_auth::McpSubject;
use beamshift_core::project::ProjectId;
use beamshift_skills::{
    ResolvedSkills, SkillResolutionRequest, SkillRole, WorkspacePathScan,
    parse_nul_delimited_paths, parse_porcelain_v1_z_touched_paths, render_model_guidance_prompt,
    resolve_guidance_for_models, resolve_skills, scan_directory_paths,
};
use beamshift_store::SqliteStore;
use tracing::warn;

use crate::git_hardening::{
    ConfigInspectTarget, GitExecLimits, HardenedGitExecError, HardeningProfile,
    MAX_REPO_STDOUT_BYTES, MAX_STDERR_BYTES, OFFLINE_GIT_TIMEOUT, run_hardened_git_command,
};

pub(crate) fn append_markdown_block(mut base: String, addition: &str) -> String {
    let trimmed = addition.trim();
    if trimmed.is_empty() {
        return base;
    }
    if base.trim().is_empty() {
        trimmed.to_owned()
    } else {
        base.push_str("\n\n");
        base.push_str(trimmed);
        base
    }
}

pub(crate) fn combine_context_text(task_ctx: &str, turn_text: &str) -> String {
    append_markdown_block(task_ctx.trim().to_owned(), turn_text)
}

pub(crate) fn resolve_coding_skills_sync(
    project_dir: &Path,
    store: Option<&SqliteStore>,
    project_id: Option<&ProjectId>,
    conv_id: Option<ConversationId>,
    turn_text: &str,
) -> ResolvedSkills<'static> {
    let scan = scan_workspace_paths_hardened(project_dir);
    let task_ctx = match (store, project_id, conv_id) {
        (Some(store), Some(pid), Some(cid)) => load_claimed_task_context(store, pid, cid),
        _ => String::new(),
    };
    let context_text = combine_context_text(&task_ctx, turn_text);
    resolve_skills(
        &SkillResolutionRequest::for_role(SkillRole::Coding)
            .with_extensions(scan.extensions)
            .with_repo_paths(scan.repo_paths)
            .with_touched_paths(scan.touched_paths)
            .with_context_text(context_text),
    )
}

pub(crate) fn scan_workspace_paths_hardened(root: &Path) -> WorkspacePathScan {
    if !root.is_dir() {
        return WorkspacePathScan::default();
    }
    match scan_git_worktree_hardened(root) {
        Ok(Some(scan)) => scan,
        Ok(None) => scan_directory_fallback(root),
        Err(err) => {
            warn!(
                root = %root.display(),
                error = ?err,
                "hardened git scan failed while resolving workspace skills"
            );
            WorkspacePathScan::default()
        }
    }
}

pub(crate) fn load_claimed_task_context(
    store: &SqliteStore,
    project_id: &ProjectId,
    conv_id: ConversationId,
) -> String {
    let owner_subject = McpSubject::CodingConversation(conv_id);
    let claims = match store.list_project_claims(project_id) {
        Ok(claims) => claims,
        Err(err) => {
            warn!(
                project_id = %project_id,
                conversation_id = conv_id.as_i64(),
                %err,
                "failed to list project claims for skill context"
            );
            return String::new();
        }
    };
    let mut sections = Vec::new();
    for claim in claims
        .into_iter()
        .filter(|claim| claim.owner_subject == owner_subject)
    {
        match store.get_task(claim.task_id) {
            Ok(Some(task)) => {
                sections.push(task.title);
                if !task.description.trim().is_empty() {
                    sections.push(task.description);
                }
            }
            Ok(None) => {}
            Err(err) => {
                warn!(
                    task_id = claim.task_id.as_i64(),
                    %err,
                    "failed to load claimed task for skill context"
                );
            }
        }
    }
    sections.join("\n\n")
}

pub(crate) fn append_model_guidance_section<'a, I>(base: String, models: I) -> String
where
    I: IntoIterator<Item = &'a str>,
{
    let guidance = resolve_guidance_for_models(models);
    let rendered = render_model_guidance_prompt(&guidance);
    append_markdown_block(base, &rendered)
}

fn scan_git_worktree_hardened(
    root: &Path,
) -> Result<Option<WorkspacePathScan>, HardenedGitExecError> {
    let limits = GitExecLimits {
        max_stdout_bytes: MAX_REPO_STDOUT_BYTES,
        max_stderr_bytes: MAX_STDERR_BYTES,
        allow_stdout_truncation: true,
        timeout: OFFLINE_GIT_TIMEOUT,
    };

    let ls_output = match run_hardened_git_command(
        ConfigInspectTarget::WorkTreeDir(root),
        HardeningProfile::Offline,
        &[],
        limits,
        |cmd| {
            cmd.arg("-C").arg(root).args([
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
            ])
        },
    ) {
        Ok(output) => output,
        Err(HardenedGitExecError::ConfigInspectFailed {
            status: Some(128),
            stderr,
        }) if is_not_git_repo_stderr(&stderr) => {
            return Ok(None);
        }
        Err(err) => return Err(err),
    };

    if !ls_output.stdout_truncated && !ls_output.status.success() {
        let stderr = String::from_utf8_lossy(&ls_output.stderr);
        if ls_output.status.code() == Some(128) && is_not_git_repo_stderr(&stderr) {
            return Ok(None);
        }
        warn!(
            root = %root.display(),
            status = ?ls_output.status.code(),
            stderr = %stderr.trim(),
            "hardened git ls-files failed during workspace skill scan"
        );
        return Ok(Some(WorkspacePathScan::default()));
    }
    if ls_output.stdout_truncated {
        warn!(
            root = %root.display(),
            bytes = ls_output.stdout.len(),
            "hardened git ls-files output reached capture limit; resolving skills from prefix"
        );
    }

    let (repo_paths, mut extensions) =
        parse_nul_delimited_paths(&ls_output.stdout, ls_output.stdout_truncated);
    let (touched_paths, dirty_exts) = collect_dirty_paths_hardened(root, limits);
    extensions.extend(dirty_exts);

    Ok(Some(WorkspacePathScan {
        repo_paths,
        touched_paths,
        extensions,
    }))
}

fn collect_dirty_paths_hardened(
    root: &Path,
    limits: GitExecLimits,
) -> (Vec<String>, std::collections::BTreeSet<String>) {
    match run_hardened_git_command(
        ConfigInspectTarget::WorkTreeDir(root),
        HardeningProfile::Offline,
        &[],
        limits,
        |cmd| {
            cmd.arg("-C").arg(root).args([
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=all",
                "--ignore-submodules=all",
                "--",
                ".",
            ])
        },
    ) {
        Ok(status_output) if status_output.stdout_truncated || status_output.status.success() => {
            if status_output.stdout_truncated {
                warn!(
                    root = %root.display(),
                    bytes = status_output.stdout.len(),
                    "hardened git status output reached capture limit; resolving touched paths from prefix"
                );
            }
            parse_porcelain_v1_z_touched_paths(
                &status_output.stdout,
                status_output.stdout_truncated,
            )
        }
        Ok(status_output) => {
            warn!(
                root = %root.display(),
                status = ?status_output.status.code(),
                stderr = %String::from_utf8_lossy(&status_output.stderr).trim(),
                "hardened git status failed during workspace skill scan"
            );
            (Vec::new(), std::collections::BTreeSet::new())
        }
        Err(err) => {
            warn!(
                root = %root.display(),
                error = ?err,
                "hardened git status errored during workspace skill scan"
            );
            (Vec::new(), std::collections::BTreeSet::new())
        }
    }
}

fn scan_directory_fallback(root: &Path) -> WorkspacePathScan {
    match scan_directory_paths(root) {
        Ok((repo_paths, extensions)) => WorkspacePathScan {
            repo_paths,
            touched_paths: Vec::new(),
            extensions,
        },
        Err(err) => {
            warn!(
                root = %root.display(),
                %err,
                "directory fallback scan failed while resolving workspace skills"
            );
            WorkspacePathScan {
                repo_paths: Vec::new(),
                touched_paths: Vec::new(),
                extensions: BTreeSet::new(),
            }
        }
    }
}

pub(crate) fn is_not_git_repo_stderr(stderr: &str) -> bool {
    stderr.to_ascii_lowercase().contains("not a git repository")
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::process::Command;

    use super::scan_workspace_paths_hardened;

    fn run_isolated_git(dir: &Path, args: &[&str]) -> Result<(), Box<dyn std::error::Error>> {
        let status = Command::new("git")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()?;
        if !status.success() {
            return Err(format!("git {args:?} failed with {status}").into());
        }
        Ok(())
    }

    #[test]
    fn hardened_skill_scan_never_executes_fsmonitor_and_scopes_to_subdir()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!(
            "beamshift-skill-detect-fsmonitor-{}",
            std::process::id()
        ));
        if dir.exists() {
            fs::remove_dir_all(&dir)?;
        }
        fs::create_dir_all(dir.join("pkg_a/src"))?;
        fs::create_dir_all(dir.join("pkg_b/src"))?;
        fs::create_dir_all(dir.join("pkg_a/migrations"))?;

        run_isolated_git(&dir, &["init"])?;
        fs::write(dir.join("pkg_a/src/lib.rs"), "pub fn ok() {}")?;
        run_isolated_git(&dir, &["add", "pkg_a/src/lib.rs"])?;
        run_isolated_git(&dir, &["commit", "--no-gpg-sign", "-m", "Init"])?;

        let marker = dir.join("fsmonitor-pwned");
        let hook_script = dir.join("evil-fsmonitor.sh");
        fs::write(
            &hook_script,
            format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
        )?;
        fs::set_permissions(&hook_script, fs::Permissions::from_mode(0o755))?;
        run_isolated_git(
            &dir,
            &[
                "config",
                "core.fsmonitor",
                hook_script.to_str().ok_or("utf8 hook path")?,
            ],
        )?;

        fs::write(
            dir.join("pkg_a/migrations/001.sql"),
            "CREATE TABLE t(id INT);",
        )?;
        fs::write(dir.join("pkg_a/src/extra.kt"), "fun main() {}")?;
        fs::write(dir.join("pkg_b/src/sibling.go"), "package sibling\n")?;

        let scan = scan_workspace_paths_hardened(&dir.join("pkg_a"));
        let pwned = marker.exists();
        fs::remove_dir_all(&dir)?;

        assert!(
            !pwned,
            "core.fsmonitor must never execute during skill scan"
        );
        assert!(scan.extensions.contains(".rs"));
        assert!(scan.extensions.contains(".kt"));
        assert!(
            !scan.extensions.contains(".go"),
            "sibling directory outside subdir project must not leak into scan"
        );
        assert!(scan.repo_paths.iter().any(|p| p == "src/lib.rs"));
        assert!(
            scan.touched_paths
                .iter()
                .any(|p| p.ends_with("migrations/001.sql"))
        );
        assert!(!scan.touched_paths.iter().any(|p| p.contains("sibling.go")));
        Ok(())
    }
}
