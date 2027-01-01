// SPDX-License-Identifier: AGPL-3.0-only

mod error;
mod exec;
mod multi_repo;
mod multi_repo_format;
mod schema;
#[cfg(test)]
mod tests;

use beamshift_core::mcp_auth::{McpPermission, McpPrincipal};
use serde_json::Value;
use tokio::task;

use crate::code_review::diff::{DiffInspectError, check_inside_work_tree};
use crate::code_review::git_ref::{resolve_commit_oid, resolve_commit_rev_spec};
use crate::code_review::git_safety::{
    ResolvedConfinedGitRepo, open_confined_existing_prefix_chain, resolve_confined_git_repo,
};

use super::types::CallToolResult;
use super::workspace_scope::{
    CallerWorkspaceScope, WorkspaceScopeError, join_rel_paths, resolve_caller_workspace_scope,
};
use super::{McpToolContext, ToolCallError, encode_json_result, parse_args, require_permission};
use error::{validate_git_ref, validate_limit, validate_max_bytes, validate_optional_path};
use exec::{GitExecutionResult, has_more_commits_after_limit, run_paged_git_op};
use schema::{
    GitDiffArgs, GitDiffOutput, GitLogArgs, GitLogOutput, GitShowArgs, GitShowOutput,
    GitStatusArgs, GitStatusOutput,
};

pub(super) use error::GitToolError;
pub(super) use schema::{schema_git_diff, schema_git_log, schema_git_show, schema_git_status};

pub(super) async fn handle_git_status(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    require_permission(principal, McpPermission::GitRead)?;
    let args: GitStatusArgs = parse_args(arguments)?;
    let path = validate_optional_path(args.path.as_deref()).map_err(ToolCallError::Git)?;
    let include_untracked = args.include_untracked.unwrap_or(true);
    let offset_bytes = args.offset_bytes.unwrap_or(0);
    let max_bytes = validate_max_bytes(args.max_bytes).map_err(ToolCallError::Git)?;

    let scope = resolve_caller_git_scope(ctx, principal)
        .await
        .map_err(ToolCallError::Git)?;
    let workspace_subdir = scope.confined_subdir.clone();
    let scope_for_run = scope.clone();
    let path_for_run = path.clone();
    let result = match run_scoped_git(scope_for_run, path_for_run, move |resolved| {
        let untracked_flag = if include_untracked {
            "--untracked-files=all"
        } else {
            "--untracked-files=no"
        };
        let pathspec = resolved.pathspec();
        run_paged_git_op(
            resolved,
            "status",
            offset_bytes,
            max_bytes,
            &[
                "status",
                "--porcelain=v1",
                "--branch",
                untracked_flag,
                "--ignore-submodules=all",
                "--",
                pathspec,
            ],
        )
    })
    .await
    {
        Ok(res) => res,
        Err(GitToolError::NotAGitRepo) => {
            let multi = multi_repo::handle_non_single_git_status(
                &scope,
                &path,
                include_untracked,
                offset_bytes,
                max_bytes,
            )
            .await
            .map_err(ToolCallError::Git)?;
            return encode_json_result(&multi);
        }
        Err(err) => return Err(ToolCallError::Git(err)),
    };

    encode_json_result(&GitStatusOutput {
        workspace_subdir,
        git_root: result.git_root,
        scope_path: result.scope_path,
        output: result.output,
        offset_bytes: result.offset_bytes,
        truncated: result.truncated,
        next_offset_bytes: result.next_offset_bytes,
        workspace_topology: None,
        total_repos: None,
        scanned_repos: None,
        scan_capped: None,
        manifest_error: None,
        failed_repos: Vec::new(),
        sample_repos: Vec::new(),
        dirty_repos: Vec::new(),
    })
}

pub(super) async fn handle_git_diff(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    require_permission(principal, McpPermission::GitRead)?;
    let args: GitDiffArgs = parse_args(arguments)?;
    let staged = args.staged.unwrap_or(false);
    let base_ref = args
        .base_ref
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|raw| validate_git_ref(raw, true))
        .transpose()
        .map_err(ToolCallError::Git)?;
    if staged && base_ref.is_some() {
        return Err(ToolCallError::Git(GitToolError::ConflictingDiffOptions));
    }
    let path = validate_optional_path(args.path.as_deref()).map_err(ToolCallError::Git)?;
    let stat_only = args.stat_only.unwrap_or(false);
    let context_lines = args.context_lines;
    let offset_bytes = args.offset_bytes.unwrap_or(0);
    let max_bytes = validate_max_bytes(args.max_bytes).map_err(ToolCallError::Git)?;

    let scope = resolve_caller_git_scope(ctx, principal)
        .await
        .map_err(ToolCallError::Git)?;
    let workspace_subdir = scope.confined_subdir.clone();
    let base_ref_for_cmd = base_ref.clone();
    let scope_for_run = scope.clone();
    let path_for_run = path.clone();
    let result = match run_scoped_git(scope_for_run, path_for_run, move |resolved| {
        let resolved_ref = base_ref_for_cmd
            .as_deref()
            .map(|spec| resolve_commit_rev_spec(resolved.git_root_dir.as_path(), spec, true))
            .transpose()
            .map_err(|err| GitToolError::Inspect(Box::new(err)))?;
        let context_flag = context_lines.map(|n| format!("-U{n}"));
        let mut cmd_args = vec![
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--ignore-submodules=all",
        ];
        if stat_only {
            cmd_args.push("--stat");
        }
        if let Some(flag) = context_flag.as_deref() {
            cmd_args.push(flag);
        }
        if staged {
            cmd_args.push("--cached");
        } else if let Some(ref_spec) = resolved_ref.as_deref() {
            cmd_args.push(ref_spec);
        }
        cmd_args.push("--");
        cmd_args.push(resolved.pathspec());
        run_paged_git_op(resolved, "diff", offset_bytes, max_bytes, &cmd_args)
    })
    .await
    {
        Ok(res) => res,
        Err(GitToolError::NotAGitRepo) => {
            let multi = multi_repo::handle_non_single_git_diff(
                &scope,
                &path,
                multi_repo::MultiRepoDiffRequest {
                    staged,
                    base_ref,
                    stat_only,
                    context_lines,
                    offset_bytes,
                    max_bytes,
                },
            )
            .await
            .map_err(ToolCallError::Git)?;
            return encode_json_result(&multi);
        }
        Err(err) => return Err(ToolCallError::Git(err)),
    };

    encode_json_result(&GitDiffOutput {
        workspace_subdir,
        git_root: result.git_root,
        scope_path: result.scope_path,
        base_ref,
        staged,
        stat_only,
        output: result.output,
        offset_bytes: result.offset_bytes,
        truncated: result.truncated,
        next_offset_bytes: result.next_offset_bytes,
        workspace_topology: None,
        total_repos: None,
        scanned_repos: None,
        scan_capped: None,
        omitted_repos: None,
        manifest_error: None,
        sample_repos: Vec::new(),
    })
}

pub(super) async fn handle_git_log(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    require_permission(principal, McpPermission::GitRead)?;
    let args: GitLogArgs = parse_args(arguments)?;
    let rev = match args.rev.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => validate_git_ref(raw, true).map_err(ToolCallError::Git)?,
        None => String::from("HEAD"),
    };
    let path = validate_optional_path(args.path.as_deref()).map_err(ToolCallError::Git)?;
    let limit = validate_limit(args.limit).map_err(ToolCallError::Git)?;
    let stat = args.stat.unwrap_or(false);
    let oneline = args.oneline.unwrap_or(true);
    let offset_bytes = args.offset_bytes.unwrap_or(0);
    let max_bytes = validate_max_bytes(args.max_bytes).map_err(ToolCallError::Git)?;

    let scope = resolve_caller_git_scope(ctx, principal)
        .await
        .map_err(ToolCallError::Git)?;
    let workspace_subdir = scope.confined_subdir.clone();
    let rev_for_cmd = rev.clone();
    let scope_for_run = scope.clone();
    let path_for_run = path.clone();
    let result = match run_scoped_git(scope_for_run, path_for_run, move |resolved| {
        let resolved_rev =
            resolve_commit_rev_spec(resolved.git_root_dir.as_path(), &rev_for_cmd, true)
                .map_err(|err| GitToolError::Inspect(Box::new(err)))?;
        let limit_str = limit.map(|n| n.to_string());
        let format_arg = if oneline {
            "--format=format:%h %ad %an %s"
        } else {
            "--format=medium"
        };
        let mut cmd_args = vec![
            "log",
            "--no-ext-diff",
            "--no-textconv",
            "--date=iso-strict",
            format_arg,
        ];
        if let Some(limit_arg) = limit_str.as_deref() {
            cmd_args.push("-n");
            cmd_args.push(limit_arg);
        }
        if stat {
            cmd_args.push("--stat");
        }
        cmd_args.push(&resolved_rev);
        cmd_args.push("--");
        cmd_args.push(resolved.pathspec());
        let mut res = run_paged_git_op(resolved, "log", offset_bytes, max_bytes, &cmd_args)?;
        if !res.truncated
            && let Some(commit_limit) = limit
            && has_more_commits_after_limit(
                resolved.git_root_dir.as_path(),
                &resolved_rev,
                resolved.pathspec(),
                commit_limit,
            )?
        {
            res.truncated = true;
        }
        Ok(res)
    })
    .await
    {
        Ok(res) => res,
        Err(GitToolError::NotAGitRepo) => {
            let multi = multi_repo::handle_non_single_git_log(
                &scope,
                &path,
                rev,
                limit,
                offset_bytes,
                max_bytes,
            )
            .await
            .map_err(ToolCallError::Git)?;
            return encode_json_result(&multi);
        }
        Err(err) => return Err(ToolCallError::Git(err)),
    };

    encode_json_result(&GitLogOutput {
        workspace_subdir,
        git_root: result.git_root,
        scope_path: result.scope_path,
        rev,
        limit,
        output: result.output,
        offset_bytes: result.offset_bytes,
        truncated: result.truncated,
        next_offset_bytes: result.next_offset_bytes,
        workspace_topology: None,
        total_repos: None,
        sample_repos: Vec::new(),
    })
}

pub(super) async fn handle_git_show(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    require_permission(principal, McpPermission::GitRead)?;
    let args: GitShowArgs = parse_args(arguments)?;
    let rev = match args.rev.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => validate_git_ref(raw, false).map_err(ToolCallError::Git)?,
        None => String::from("HEAD"),
    };
    let path = validate_optional_path(args.path.as_deref()).map_err(ToolCallError::Git)?;
    let stat_only = args.stat_only.unwrap_or(false);
    let file_content = args.file_content.unwrap_or(false);
    if file_content && path.is_empty() {
        return Err(ToolCallError::Git(GitToolError::FileContentRequiresPath));
    }
    if file_content && stat_only {
        return Err(ToolCallError::Git(GitToolError::ConflictingShowOptions));
    }
    let offset_bytes = args.offset_bytes.unwrap_or(0);
    let max_bytes = validate_max_bytes(args.max_bytes).map_err(ToolCallError::Git)?;

    let scope = resolve_caller_git_scope(ctx, principal)
        .await
        .map_err(ToolCallError::Git)?;
    let workspace_subdir = scope.confined_subdir.clone();
    let rev_for_cmd = rev.clone();
    let scope_for_run = scope.clone();
    let path_for_run = path.clone();
    let result = match run_scoped_git(scope_for_run, path_for_run, move |resolved| {
        let commit_oid = resolve_commit_oid(resolved.git_root_dir.as_path(), &rev_for_cmd)
            .map_err(|err| GitToolError::Inspect(Box::new(err)))?;
        if file_content {
            if resolved.scope_rel_to_git_root.is_empty() {
                return Err(GitToolError::FileContentRequiresPath);
            }
            let object_spec = format!("{commit_oid}:{}", resolved.scope_rel_to_git_root);
            run_paged_git_op(
                resolved,
                "cat-file",
                offset_bytes,
                max_bytes,
                &["cat-file", "blob", &object_spec],
            )
        } else {
            let mut cmd_args = vec![
                "show",
                "--no-ext-diff",
                "--no-textconv",
                "--ignore-submodules=all",
            ];
            if stat_only {
                cmd_args.push("--stat");
            }
            cmd_args.push(&commit_oid);
            cmd_args.push("--");
            cmd_args.push(resolved.pathspec());
            run_paged_git_op(resolved, "show", offset_bytes, max_bytes, &cmd_args)
        }
    })
    .await
    {
        Ok(res) => res,
        Err(GitToolError::NotAGitRepo) => {
            let multi = multi_repo::handle_non_single_git_show(
                &scope,
                &path,
                rev,
                stat_only,
                file_content,
                offset_bytes,
                max_bytes,
            )
            .await
            .map_err(ToolCallError::Git)?;
            return encode_json_result(&multi);
        }
        Err(err) => return Err(ToolCallError::Git(err)),
    };

    encode_json_result(&GitShowOutput {
        workspace_subdir,
        git_root: result.git_root,
        scope_path: result.scope_path,
        rev,
        stat_only,
        file_content,
        output: result.output,
        offset_bytes: result.offset_bytes,
        truncated: result.truncated,
        next_offset_bytes: result.next_offset_bytes,
        workspace_topology: None,
        total_repos: None,
        sample_repos: Vec::new(),
    })
}

async fn resolve_caller_git_scope(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
) -> Result<CallerWorkspaceScope, GitToolError> {
    resolve_caller_workspace_scope(ctx, principal)
        .await
        .map_err(|err| match err {
            WorkspaceScopeError::ProjectNotFound => GitToolError::ProjectNotFound,
            WorkspaceScopeError::SubagentNotFound => GitToolError::SubagentNotFound,
            WorkspaceScopeError::InvalidWorkspaceSubdir(err) => {
                GitToolError::Inspect(Box::new(DiffInspectError::InvalidWorkspaceSubdir(err)))
            }
            WorkspaceScopeError::WorkspaceUnavailable(err) => {
                GitToolError::WorkspaceUnavailable(err)
            }
            WorkspaceScopeError::Store(err) => GitToolError::Store(err),
            WorkspaceScopeError::BlockingTask(err) => GitToolError::BlockingTask(err),
        })
}

async fn run_scoped_git<F>(
    scope: CallerWorkspaceScope,
    extra_path: String,
    execute: F,
) -> Result<GitExecutionResult, GitToolError>
where
    F: FnOnce(&ResolvedConfinedGitRepo) -> Result<GitExecutionResult, GitToolError>
        + Send
        + 'static,
{
    task::spawn_blocking(move || {
        let target_rel = join_rel_paths(&scope.confined_subdir, &extra_path);
        let chain = open_confined_existing_prefix_chain(
            &scope.workspace_root,
            &scope.confined_subdir,
            &extra_path,
        )
        .map_err(|err| GitToolError::Inspect(Box::new(err)))?;
        let resolved = resolve_confined_git_repo(chain, &target_rel)
            .map_err(|err| GitToolError::Inspect(Box::new(err)))?
            .ok_or(GitToolError::NotAGitRepo)?;
        let inside = check_inside_work_tree(resolved.git_root_dir.as_path())
            .map_err(|err| GitToolError::Inspect(Box::new(err)))?;
        if !inside {
            return Err(GitToolError::NotAGitRepo);
        }
        execute(&resolved)
    })
    .await
    .map_err(GitToolError::BlockingTask)?
}
