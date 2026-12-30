// SPDX-License-Identifier: AGPL-3.0-only

mod error;
mod schema;
#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::sync::Arc;

use beamshift_core::mcp_auth::{McpPermission, McpPrincipal, McpSubject};
use beamshift_core::project::ProjectStore;
use beamshift_core::subagent::{SubagentStore, normalize_workspace_subdir};
use serde_json::Value;
use tokio::task;

use crate::code_review::diff::{
    DiffInspectError, check_inside_work_tree, map_failed_git_output, run_git_raw,
};
use crate::code_review::git_safety::{
    ResolvedConfinedGitRepo, decode_bounded_text, open_confined_existing_prefix_chain,
    resolve_confined_git_repo,
};
use crate::task_claims::resolve_project_checkout_context;

use super::types::CallToolResult;
use super::{McpToolContext, ToolCallError, encode_json_result, parse_args, require_permission};
use error::{
    validate_context_lines, validate_git_ref, validate_limit, validate_max_bytes,
    validate_optional_path,
};
use schema::{
    GitDiffArgs, GitDiffOutput, GitLogArgs, GitLogOutput, GitShowArgs, GitShowOutput,
    GitStatusArgs, GitStatusOutput,
};

pub(super) use error::GitToolError;
pub(super) use schema::{schema_git_diff, schema_git_log, schema_git_show, schema_git_status};

struct CallerGitScope {
    workspace_root: PathBuf,
    confined_subdir: String,
}

struct GitExecutionResult {
    git_root: String,
    scope_path: String,
    output: String,
    truncated: bool,
}

pub(super) async fn handle_git_status(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    require_permission(principal, McpPermission::GitRead)?;
    let args: GitStatusArgs = parse_args(arguments)?;
    let path = validate_optional_path(args.path.as_deref()).map_err(ToolCallError::Git)?;
    let include_untracked = args.include_untracked.unwrap_or(true);
    let max_bytes = validate_max_bytes(args.max_bytes).map_err(ToolCallError::Git)?;

    let scope = resolve_caller_git_scope(ctx, principal)
        .await
        .map_err(ToolCallError::Git)?;
    let workspace_subdir = scope.confined_subdir.clone();
    let result = run_scoped_git(scope, path, max_bytes, move |resolved, cap| {
        let untracked_flag = if include_untracked {
            "--untracked-files=all"
        } else {
            "--untracked-files=no"
        };
        let pathspec = resolved.pathspec();
        run_bounded_git_op(
            resolved,
            "status",
            cap,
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
    .map_err(ToolCallError::Git)?;

    encode_json_result(&GitStatusOutput {
        workspace_subdir,
        git_root: result.git_root,
        scope_path: result.scope_path,
        output: result.output,
        truncated: result.truncated,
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
    let context_lines = validate_context_lines(args.context_lines).map_err(ToolCallError::Git)?;
    let max_bytes = validate_max_bytes(args.max_bytes).map_err(ToolCallError::Git)?;

    let scope = resolve_caller_git_scope(ctx, principal)
        .await
        .map_err(ToolCallError::Git)?;
    let workspace_subdir = scope.confined_subdir.clone();
    let base_ref_for_cmd = base_ref.clone();
    let result = run_scoped_git(scope, path, max_bytes, move |resolved, cap| {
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
        } else if let Some(ref_spec) = base_ref_for_cmd.as_deref() {
            cmd_args.push(ref_spec);
        }
        cmd_args.push("--");
        cmd_args.push(resolved.pathspec());
        run_bounded_git_op(resolved, "diff", cap, &cmd_args)
    })
    .await
    .map_err(ToolCallError::Git)?;

    encode_json_result(&GitDiffOutput {
        workspace_subdir,
        git_root: result.git_root,
        scope_path: result.scope_path,
        base_ref,
        staged,
        stat_only,
        output: result.output,
        truncated: result.truncated,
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
    let max_bytes = validate_max_bytes(args.max_bytes).map_err(ToolCallError::Git)?;

    let scope = resolve_caller_git_scope(ctx, principal)
        .await
        .map_err(ToolCallError::Git)?;
    let workspace_subdir = scope.confined_subdir.clone();
    let rev_for_cmd = rev.clone();
    let result = run_scoped_git(scope, path, max_bytes, move |resolved, cap| {
        let limit_str = limit.to_string();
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
            "-n",
            &limit_str,
        ];
        if stat {
            cmd_args.push("--stat");
        }
        cmd_args.push(&rev_for_cmd);
        cmd_args.push("--");
        cmd_args.push(resolved.pathspec());
        run_bounded_git_op(resolved, "log", cap, &cmd_args)
    })
    .await
    .map_err(ToolCallError::Git)?;

    encode_json_result(&GitLogOutput {
        workspace_subdir,
        git_root: result.git_root,
        scope_path: result.scope_path,
        rev,
        limit,
        output: result.output,
        truncated: result.truncated,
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
    let max_bytes = validate_max_bytes(args.max_bytes).map_err(ToolCallError::Git)?;

    let scope = resolve_caller_git_scope(ctx, principal)
        .await
        .map_err(ToolCallError::Git)?;
    let workspace_subdir = scope.confined_subdir.clone();
    let rev_for_cmd = rev.clone();
    let result = run_scoped_git(scope, path, max_bytes, move |resolved, cap| {
        if file_content {
            if resolved.scope_rel_to_git_root.is_empty() {
                return Err(GitToolError::FileContentRequiresPath);
            }
            let object_spec = format!("{rev_for_cmd}:{}", resolved.scope_rel_to_git_root);
            run_bounded_git_op(
                resolved,
                "cat-file",
                cap,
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
            cmd_args.push(&rev_for_cmd);
            cmd_args.push("--");
            cmd_args.push(resolved.pathspec());
            run_bounded_git_op(resolved, "show", cap, &cmd_args)
        }
    })
    .await
    .map_err(ToolCallError::Git)?;

    encode_json_result(&GitShowOutput {
        workspace_subdir,
        git_root: result.git_root,
        scope_path: result.scope_path,
        rev,
        stat_only,
        file_content,
        output: result.output,
        truncated: result.truncated,
    })
}

async fn resolve_caller_git_scope(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
) -> Result<CallerGitScope, GitToolError> {
    let store = Arc::clone(ctx.store);
    let project_id = principal.project_id.clone();
    let subject = principal.sub.clone();
    let (project, raw_subdir) = task::spawn_blocking(move || {
        let project = store
            .get_project(&project_id)
            .map_err(GitToolError::Store)?
            .ok_or(GitToolError::ProjectNotFound)?;
        let subdir = if let McpSubject::Subagent(sid) = subject {
            let run = store
                .get_subagent(sid)
                .map_err(GitToolError::Store)?
                .filter(|r| r.project_id == project_id)
                .ok_or(GitToolError::SubagentNotFound)?;
            run.workspace_subdir
        } else {
            String::new()
        };
        Ok((project, subdir))
    })
    .await
    .map_err(GitToolError::BlockingTask)??;

    let confined_subdir = normalize_workspace_subdir(&raw_subdir).map_err(|err| {
        GitToolError::Inspect(Box::new(DiffInspectError::InvalidWorkspaceSubdir(err)))
    })?;
    let checkout = resolve_project_checkout_context(&ctx.claim_runtime, &principal.sub, &project)
        .await
        .map_err(|err| GitToolError::WorkspaceUnavailable(Box::new(err)))?;

    Ok(CallerGitScope {
        workspace_root: checkout.caller_host_root,
        confined_subdir,
    })
}

async fn run_scoped_git<F>(
    scope: CallerGitScope,
    extra_path: String,
    max_bytes: usize,
    execute: F,
) -> Result<GitExecutionResult, GitToolError>
where
    F: FnOnce(&ResolvedConfinedGitRepo, usize) -> Result<GitExecutionResult, GitToolError>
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
        execute(&resolved, max_bytes)
    })
    .await
    .map_err(GitToolError::BlockingTask)?
}

fn run_bounded_git_op(
    resolved: &ResolvedConfinedGitRepo,
    operation: &'static str,
    max_bytes: usize,
    args: &[&str],
) -> Result<GitExecutionResult, GitToolError> {
    let out = run_git_raw(
        resolved.git_root_dir.as_path(),
        operation,
        max_bytes,
        true,
        args,
    )
    .map_err(|err| GitToolError::Inspect(Box::new(err)))?;
    if !out.stdout_truncated && !out.status.success() {
        return Err(GitToolError::Inspect(Box::new(map_failed_git_output(
            operation, &out,
        ))));
    }
    let output = decode_bounded_text(&out.stdout, out.stdout_truncated);
    Ok(GitExecutionResult {
        git_root: resolved.git_root_rel_to_workspace.clone(),
        scope_path: resolved.pathspec().to_owned(),
        output,
        truncated: out.stdout_truncated,
    })
}

fn join_rel_paths(base: &str, extra: &str) -> String {
    match (base.is_empty(), extra.is_empty()) {
        (true, true) => String::new(),
        (false, true) => base.to_owned(),
        (true, false) => extra.to_owned(),
        (false, false) => format!("{base}/{extra}"),
    }
}
