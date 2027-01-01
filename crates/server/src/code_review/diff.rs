// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::path::Path;

use beamshift_core::subagent::normalize_workspace_subdir;
use beamshift_skills::{
    extract_extensions_from_paths, parse_nul_delimited_paths, parse_porcelain_v1_z_touched_paths,
    scan_directory_paths,
};
use tracing::warn;

use crate::git_hardening::{
    CapturedGitOutput, ConfigInspectTarget, GitExecLimits, HardeningProfile, MAX_REPO_STDOUT_BYTES,
    MAX_STDERR_BYTES, OFFLINE_GIT_TIMEOUT, run_hardened_git_command_window,
};
use crate::skill_detect::is_not_git_repo_stderr;

pub use super::diff_error::DiffInspectError;
pub(crate) use super::diff_error::{map_failed_git_output, map_hardened_error};
use super::git_ref::{resolve_commit_rev_spec, validate_git_ref};
use super::git_safety::{
    ConfinedDirEntry, decode_bounded_text, open_confined_workspace_chain, read_confined_agents_md,
    resolve_confined_git_repo,
};
use super::multi_repo_diff::inspect_multi_repo_workspace_diff;

pub(super) const MAX_DIFF_STAT_BYTES: usize = 64 * 1024;
pub(super) const MAX_DIFF_EXCERPT_BYTES: usize = 48 * 1024;
const DIFF_EXTRA_OVERRIDES: &[(&str, &str)] = &[
    ("core.quotePath", "false"),
    ("color.ui", "false"),
    ("diff.noprefix", "false"),
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct WorkspaceDiffSnapshot {
    pub(crate) base_ref: Option<String>,
    pub(crate) workspace_subdir: String,
    pub(crate) git_root: String,
    pub(crate) scope_rel_to_git_root: String,
    pub(crate) is_git_repo: bool,
    pub(crate) repo_paths: Vec<String>,
    pub(crate) touched_paths: Vec<String>,
    pub(crate) extensions: BTreeSet<String>,
    pub(crate) diff_stat: String,
    pub(crate) diff_excerpt: String,
    pub(crate) diff_truncated: bool,
    pub(crate) agents_md: Option<String>,
}

impl WorkspaceDiffSnapshot {
    #[must_use]
    pub(crate) fn scope_relative_path<'a>(&self, git_rel_path: &'a str) -> &'a str {
        if self.scope_rel_to_git_root.is_empty() {
            return git_rel_path;
        }
        git_rel_path
            .strip_prefix(&self.scope_rel_to_git_root)
            .and_then(|rest| rest.strip_prefix('/'))
            .unwrap_or(git_rel_path)
    }
}

pub(crate) fn validate_base_ref(raw: &str) -> Result<String, DiffInspectError> {
    validate_git_ref(raw, true).map_err(|reason| DiffInspectError::InvalidBaseRef {
        raw: raw.to_owned(),
        reason,
    })
}

pub(crate) fn inspect_workspace_diff(
    workspace_root: &Path,
    workspace_subdir: &str,
    base_ref: Option<&str>,
) -> Result<WorkspaceDiffSnapshot, DiffInspectError> {
    let normalized_subdir = normalize_workspace_subdir(workspace_subdir)
        .map_err(DiffInspectError::InvalidWorkspaceSubdir)?;
    let validated_base_ref = base_ref.map(validate_base_ref).transpose()?;
    let chain = open_confined_workspace_chain(workspace_root, &normalized_subdir)?;
    let agents_md = read_agents_md_from_chain(&chain)?;
    let target_path = chain.last().map_or_else(
        || workspace_root.to_path_buf(),
        |entry| entry.dir.as_path().to_path_buf(),
    );

    let Some(resolved_repo) = resolve_confined_git_repo(chain, &normalized_subdir)? else {
        if let Some(multi_snapshot) = inspect_multi_repo_workspace_diff(
            workspace_root,
            &normalized_subdir,
            validated_base_ref.as_deref(),
            agents_md.clone(),
        )? {
            return Ok(multi_snapshot);
        }
        if validated_base_ref.is_some() {
            return Err(DiffInspectError::NotAGitRepo);
        }
        return Ok(build_non_git_snapshot(
            &target_path,
            normalized_subdir,
            agents_md,
        ));
    };
    let git_root_path = resolved_repo.git_root_dir.as_path();

    if !check_inside_work_tree(git_root_path)? {
        if validated_base_ref.is_some() {
            return Err(DiffInspectError::NotAGitRepo);
        }
        return Ok(build_non_git_snapshot(
            &target_path,
            normalized_subdir,
            agents_md,
        ));
    }

    let resolved_base_ref = validated_base_ref
        .as_deref()
        .map(|spec| resolve_commit_rev_spec(git_root_path, spec, true))
        .transpose()?;
    let pathspec = resolved_repo.pathspec();
    let repo_paths = collect_repo_paths(git_root_path, pathspec)?;
    let include_uncommitted = validated_base_ref
        .as_deref()
        .is_none_or(|spec| !spec.contains(".."));
    let (uncommitted_touched, status_truncated) = if include_uncommitted {
        collect_status_paths(git_root_path, pathspec)?
    } else {
        (Vec::new(), false)
    };
    let git_diff = collect_git_diff(
        git_root_path,
        pathspec,
        resolved_base_ref.as_deref(),
        &uncommitted_touched,
        status_truncated,
    )?;

    let extensions = if git_diff.touched_paths.is_empty() {
        extract_extensions_from_paths(&repo_paths)
    } else {
        extract_extensions_from_paths(&git_diff.touched_paths)
    };

    Ok(WorkspaceDiffSnapshot {
        base_ref: validated_base_ref,
        workspace_subdir: normalized_subdir,
        git_root: resolved_repo.git_root_rel_to_workspace,
        scope_rel_to_git_root: resolved_repo.scope_rel_to_git_root,
        is_git_repo: git_diff.is_git_repo,
        repo_paths,
        touched_paths: git_diff.touched_paths,
        extensions,
        diff_stat: git_diff.diff_stat,
        diff_excerpt: git_diff.diff_excerpt,
        diff_truncated: git_diff.diff_truncated,
        agents_md,
    })
}

pub(super) struct CollectedGitDiff {
    pub(super) is_git_repo: bool,
    pub(super) touched_paths: Vec<String>,
    pub(super) diff_stat: String,
    pub(super) diff_excerpt: String,
    pub(super) diff_truncated: bool,
}

fn read_agents_md_from_chain(
    chain: &[ConfinedDirEntry],
) -> Result<Option<String>, DiffInspectError> {
    for entry in chain.iter().rev() {
        if let Some(content) = read_confined_agents_md(&entry.dir)? {
            return Ok(Some(content));
        }
    }
    Ok(None)
}

fn build_non_git_snapshot(
    target_path: &Path,
    normalized_subdir: String,
    agents_md: Option<String>,
) -> WorkspaceDiffSnapshot {
    let repo_paths = match scan_directory_paths(target_path) {
        Ok((paths, _)) => prefix_paths(paths, &normalized_subdir),
        Err(err) => {
            warn!(
                path = %target_path.display(),
                %err,
                "directory fallback scan failed during code review diff inspection"
            );
            Vec::new()
        }
    };
    let extensions = extract_extensions_from_paths(&repo_paths);
    WorkspaceDiffSnapshot {
        base_ref: None,
        workspace_subdir: normalized_subdir,
        git_root: String::new(),
        scope_rel_to_git_root: String::new(),
        is_git_repo: false,
        repo_paths,
        touched_paths: Vec::new(),
        extensions,
        diff_stat: String::new(),
        diff_excerpt: String::new(),
        diff_truncated: false,
        agents_md,
    }
}

fn prefix_paths(paths: Vec<String>, normalized_subdir: &str) -> Vec<String> {
    if normalized_subdir.is_empty() {
        return paths;
    }
    paths
        .into_iter()
        .map(|path| format!("{normalized_subdir}/{path}"))
        .collect()
}

pub(crate) fn check_inside_work_tree(root_path: &Path) -> Result<bool, DiffInspectError> {
    let out = match run_git_raw(
        root_path,
        "rev-parse",
        MAX_DIFF_STAT_BYTES,
        false,
        &["rev-parse", "--is-inside-work-tree"],
    ) {
        Ok(output) => output,
        Err(DiffInspectError::NotAGitRepo) => return Ok(false),
        Err(err) => return Err(err),
    };
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).trim() == "true");
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.code() == Some(128) && is_not_git_repo_stderr(&stderr) {
        return Ok(false);
    }
    Err(map_failed_git_output("rev-parse", &out))
}

pub(super) fn collect_repo_paths(
    root_path: &Path,
    pathspec: &str,
) -> Result<Vec<String>, DiffInspectError> {
    let out = run_git_raw(
        root_path,
        "ls-files",
        MAX_REPO_STDOUT_BYTES,
        true,
        &[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
            pathspec,
        ],
    )?;
    if !out.stdout_truncated && !out.status.success() {
        return Err(map_failed_git_output("ls-files", &out));
    }
    if out.stdout_truncated {
        warn!(
            root = %root_path.display(),
            bytes = out.stdout.len(),
            "git ls-files output reached capture limit during code review"
        );
    }
    let (repo_paths, _) = parse_nul_delimited_paths(&out.stdout, out.stdout_truncated);
    Ok(repo_paths)
}

pub(super) fn collect_status_paths(
    root_path: &Path,
    pathspec: &str,
) -> Result<(Vec<String>, bool), DiffInspectError> {
    let out = run_git_raw(
        root_path,
        "status",
        MAX_REPO_STDOUT_BYTES,
        true,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=all",
            "--",
            pathspec,
        ],
    )?;
    if !out.stdout_truncated && !out.status.success() {
        return Err(map_failed_git_output("status", &out));
    }
    let (touched, _) = parse_porcelain_v1_z_touched_paths(&out.stdout, out.stdout_truncated);
    Ok((touched, out.stdout_truncated))
}

pub(super) fn collect_git_diff(
    root_path: &Path,
    pathspec: &str,
    base_ref: Option<&str>,
    uncommitted_touched: &[String],
    status_truncated: bool,
) -> Result<CollectedGitDiff, DiffInspectError> {
    let ref_spec = base_ref.unwrap_or("HEAD");
    let raw = run_git_raw(
        root_path,
        "diff --name-only",
        MAX_REPO_STDOUT_BYTES,
        true,
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--name-only",
            "-z",
            "--ignore-submodules=all",
            ref_spec,
            "--",
            pathspec,
        ],
    )?;
    if raw.stdout_truncated || raw.status.success() {
        let (diff_paths, _) = parse_nul_delimited_paths(&raw.stdout, raw.stdout_truncated);
        let mut merged: BTreeSet<String> = diff_paths.into_iter().collect();
        if base_ref.is_none_or(|spec| !spec.contains("..")) {
            merged.extend(uncommitted_touched.iter().cloned());
        }
        let (diff_stat, diff_excerpt, stat_or_excerpt_truncated) =
            collect_stat_and_excerpt(root_path, pathspec, None, Some(ref_spec))?;
        return Ok(CollectedGitDiff {
            is_git_repo: true,
            touched_paths: merged.into_iter().collect(),
            diff_stat,
            diff_excerpt,
            diff_truncated: status_truncated || raw.stdout_truncated || stat_or_excerpt_truncated,
        });
    }
    if base_ref.is_none() {
        let stderr = String::from_utf8_lossy(&raw.stderr);
        if is_unborn_head_stderr(&stderr) {
            let touched: BTreeSet<String> = uncommitted_touched.iter().cloned().collect();
            return collect_unborn_head_diff(root_path, pathspec, touched, status_truncated);
        }
    }
    Err(map_failed_git_output("diff --name-only", &raw))
}

fn collect_stat_and_excerpt(
    root_path: &Path,
    pathspec: &str,
    extra_flag: Option<&str>,
    ref_spec: Option<&str>,
) -> Result<(String, String, bool), DiffInspectError> {
    let run = |op: &'static str, max_bytes: usize, stat: bool| {
        let mut args = vec![
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--ignore-submodules=all",
        ];
        args.extend(extra_flag);
        if stat {
            args.push("--stat");
        }
        args.extend(ref_spec);
        args.extend(["--", pathspec]);
        let out = run_git_raw(root_path, op, max_bytes, true, &args)?;
        if out.stdout_truncated || out.status.success() {
            Ok((
                decode_bounded_text(&out.stdout, out.stdout_truncated),
                out.stdout_truncated,
            ))
        } else {
            Err(map_failed_git_output(op, &out))
        }
    };
    let (diff_stat, stat_truncated) = run("diff --stat", MAX_DIFF_STAT_BYTES, true)?;
    let (diff_excerpt, excerpt_truncated) = run("diff", MAX_DIFF_EXCERPT_BYTES, false)?;
    Ok((diff_stat, diff_excerpt, stat_truncated || excerpt_truncated))
}

fn collect_unborn_head_diff(
    root_path: &Path,
    pathspec: &str,
    touched: BTreeSet<String>,
    status_truncated: bool,
) -> Result<CollectedGitDiff, DiffInspectError> {
    let (c_stat, c_diff, c_trunc) =
        collect_stat_and_excerpt(root_path, pathspec, Some("--cached"), None)?;
    let (w_stat, w_diff, w_trunc) = collect_stat_and_excerpt(root_path, pathspec, None, None)?;
    let combined_stat = join_non_empty(&c_stat, &w_stat);
    let combined_stat_trunc = combined_stat.len() > MAX_DIFF_STAT_BYTES;
    let diff_stat = if combined_stat_trunc {
        decode_bounded_text(&combined_stat.as_bytes()[..MAX_DIFF_STAT_BYTES], true)
    } else {
        combined_stat
    };
    let combined = join_non_empty(&c_diff, &w_diff);
    let combined_trunc = combined.len() > MAX_DIFF_EXCERPT_BYTES;
    let diff_excerpt = if combined_trunc {
        decode_bounded_text(&combined.as_bytes()[..MAX_DIFF_EXCERPT_BYTES], true)
    } else {
        combined
    };
    Ok(CollectedGitDiff {
        is_git_repo: true,
        touched_paths: touched.into_iter().collect(),
        diff_stat,
        diff_excerpt,
        diff_truncated: status_truncated
            || c_trunc
            || w_trunc
            || combined_stat_trunc
            || combined_trunc,
    })
}

pub(crate) fn run_git_raw(
    root_path: &Path,
    operation: &'static str,
    max_stdout_bytes: usize,
    allow_stdout_truncation: bool,
    args: &[&str],
) -> Result<CapturedGitOutput, DiffInspectError> {
    run_git_raw_window(
        root_path,
        operation,
        0,
        max_stdout_bytes,
        allow_stdout_truncation,
        args,
    )
}

pub(crate) fn run_git_raw_window(
    root_path: &Path,
    operation: &'static str,
    skip_stdout_bytes: usize,
    max_stdout_bytes: usize,
    allow_stdout_truncation: bool,
    args: &[&str],
) -> Result<CapturedGitOutput, DiffInspectError> {
    run_hardened_git_command_window(
        ConfigInspectTarget::WorkTreeDir(root_path),
        HardeningProfile::Offline,
        DIFF_EXTRA_OVERRIDES,
        skip_stdout_bytes,
        GitExecLimits {
            max_stdout_bytes,
            max_stderr_bytes: MAX_STDERR_BYTES,
            allow_stdout_truncation,
            timeout: OFFLINE_GIT_TIMEOUT,
        },
        |cmd| {
            let cmd = cmd
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_COMMON_DIR")
                .env_remove("GIT_INDEX_FILE")
                .env_remove("GIT_OBJECT_DIRECTORY")
                .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES");
            let cmd = if let Some(parent) = root_path.parent() {
                cmd.env("GIT_CEILING_DIRECTORIES", parent)
            } else {
                cmd
            };
            cmd.arg("--literal-pathspecs")
                .arg("-C")
                .arg(root_path)
                .args(args)
        },
    )
    .map_err(|err| map_hardened_error(operation, err))
}

fn join_non_empty(first: &str, second: &str) -> String {
    match (first.trim().is_empty(), second.trim().is_empty()) {
        (true, true) => String::new(),
        (false, true) => first.to_owned(),
        (true, false) => second.to_owned(),
        (false, false) => format!("{first}\n{second}"),
    }
}

fn is_unborn_head_stderr(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("unknown revision")
        || lower.contains("ambiguous argument 'head'")
        || lower.contains("bad revision 'head'")
}
