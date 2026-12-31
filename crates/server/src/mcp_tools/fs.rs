// SPDX-License-Identifier: AGPL-3.0-only

mod confined;
mod error;
mod gitignore;
mod glob;
mod grep;
mod schema;
#[cfg(test)]
mod tests;
mod walk;

use beamshift_core::mcp_auth::{McpPermission, McpPrincipal};
use serde_json::Value;
use tokio::task;

use super::types::CallToolResult;
use super::workspace_scope::resolve_caller_workspace_scope;
use super::{McpToolContext, ToolCallError, encode_json_result, parse_args, require_permission};
use confined::WalkFilter;
use error::{
    validate_glob_pattern, validate_grep_pattern, validate_max_bytes, validate_max_depth,
    validate_max_entries, validate_max_matches, validate_max_results, validate_optional_fs_path,
};
use glob::{compile_glob_regex, compile_search_regex};
use grep::{GrepRequest, execute_grep};
use schema::{FsGlobArgs, FsGrepArgs, FsListDirArgs};
use walk::{GlobRequest, ListDirRequest, execute_glob, execute_list_dir};

pub(super) use error::FsToolError;
pub(super) use schema::{schema_fs_glob, schema_fs_grep, schema_fs_list_dir};

pub(super) async fn handle_fs_list_dir(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    require_permission(principal, McpPermission::FilesRead)?;
    let args: FsListDirArgs = parse_args(arguments)?;
    let path = validate_optional_fs_path(args.path.as_deref()).map_err(ToolCallError::Fs)?;
    let max_depth = validate_max_depth(args.max_depth).map_err(ToolCallError::Fs)?;
    let max_entries = validate_max_entries(args.max_entries).map_err(ToolCallError::Fs)?;
    let offset = args.offset.unwrap_or(0);
    let max_bytes = validate_max_bytes(args.max_bytes).map_err(ToolCallError::Fs)?;
    let filter = WalkFilter {
        include_hidden: args.include_hidden.unwrap_or(false),
        respect_gitignore: args.respect_gitignore.unwrap_or(true),
    };

    let scope = resolve_caller_workspace_scope(ctx, principal)
        .await
        .map_err(|err| ToolCallError::Fs(FsToolError::from(err)))?;
    let request = ListDirRequest {
        path,
        max_depth,
        filter,
        max_entries,
        offset,
        max_bytes,
    };
    let output = task::spawn_blocking(move || execute_list_dir(&scope, &request))
        .await
        .map_err(|err| ToolCallError::Fs(FsToolError::BlockingTask(err)))?
        .map_err(ToolCallError::Fs)?;

    encode_json_result(&output)
}

pub(super) async fn handle_fs_glob(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    require_permission(principal, McpPermission::FilesRead)?;
    let args: FsGlobArgs = parse_args(arguments)?;
    let pattern = validate_glob_pattern(&args.pattern).map_err(ToolCallError::Fs)?;
    let matcher = compile_glob_regex(&pattern, false).map_err(ToolCallError::Fs)?;
    let path = validate_optional_fs_path(args.path.as_deref()).map_err(ToolCallError::Fs)?;
    let max_results = validate_max_results(args.max_results).map_err(ToolCallError::Fs)?;
    let offset = args.offset.unwrap_or(0);
    let max_bytes = validate_max_bytes(args.max_bytes).map_err(ToolCallError::Fs)?;
    let filter = WalkFilter {
        include_hidden: args.include_hidden.unwrap_or(false),
        respect_gitignore: args.respect_gitignore.unwrap_or(true),
    };

    let scope = resolve_caller_workspace_scope(ctx, principal)
        .await
        .map_err(|err| ToolCallError::Fs(FsToolError::from(err)))?;
    let request = GlobRequest {
        path,
        pattern,
        matcher,
        filter,
        max_results,
        offset,
        max_bytes,
    };
    let output = task::spawn_blocking(move || execute_glob(&scope, request))
        .await
        .map_err(|err| ToolCallError::Fs(FsToolError::BlockingTask(err)))?
        .map_err(ToolCallError::Fs)?;

    encode_json_result(&output)
}

pub(super) async fn handle_fs_grep(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    require_permission(principal, McpPermission::FilesRead)?;
    let args: FsGrepArgs = parse_args(arguments)?;
    let pattern = validate_grep_pattern(&args.pattern).map_err(ToolCallError::Fs)?;
    let is_regex = args.regex.unwrap_or(false);
    let case_insensitive = args.case_insensitive.unwrap_or(false);
    let matcher =
        compile_search_regex(&pattern, is_regex, case_insensitive).map_err(ToolCallError::Fs)?;
    let file_glob = args
        .glob
        .as_deref()
        .map(|raw| {
            let validated = validate_glob_pattern(raw)?;
            compile_glob_regex(&validated, true)
        })
        .transpose()
        .map_err(ToolCallError::Fs)?;
    let path = validate_optional_fs_path(args.path.as_deref()).map_err(ToolCallError::Fs)?;
    let max_matches = validate_max_matches(args.max_matches).map_err(ToolCallError::Fs)?;
    let offset = args.offset.unwrap_or(0);
    let max_bytes = validate_max_bytes(args.max_bytes).map_err(ToolCallError::Fs)?;
    let filter = WalkFilter {
        include_hidden: args.include_hidden.unwrap_or(false),
        respect_gitignore: args.respect_gitignore.unwrap_or(true),
    };

    let scope = resolve_caller_workspace_scope(ctx, principal)
        .await
        .map_err(|err| ToolCallError::Fs(FsToolError::from(err)))?;
    let request = GrepRequest {
        path,
        pattern,
        is_regex,
        matcher,
        file_glob,
        filter,
        max_matches,
        offset,
        max_bytes,
    };
    let output = task::spawn_blocking(move || execute_grep(&scope, request))
        .await
        .map_err(|err| ToolCallError::Fs(FsToolError::BlockingTask(err)))?
        .map_err(ToolCallError::Fs)?;

    encode_json_result(&output)
}
