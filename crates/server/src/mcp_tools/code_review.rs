// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;

use beamshift_contracts::ReasoningEffortLevel;
use beamshift_core::mcp_auth::{McpPermission, McpPrincipal};
use beamshift_harness::CanonicalModelSlug;
use beamshift_skills::all_review_lenses;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::code_review::{
    CodeReviewDeps, CodeReviewRequest, CodeReviewResult, ReviewerSpawnOutcome, run_code_review,
};
use crate::subagent_manager::invocation::{
    CODE_REVIEW_ALLOWED_KEYS, extract_allowlisted_json_object, has_json_key,
};

use super::types::CallToolResult;
use super::{McpToolContext, ToolCallError, encode_json_result, parse_args, require_permission};

const NEXT_STEP_MESSAGE: &str = "End your turn without polling; Beamshift will wake you as each reviewer submits its structured findings via `subagent_get_result`.";

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct CodeReviewArgs {
    focus: Option<String>,
    base_ref: Option<String>,
    task_id: Option<i64>,
    author_summary: Option<String>,
    author_model: Option<String>,
    previous_findings: Option<String>,
    #[serde(default)]
    workspace_subdir: String,
    lenses: Option<Vec<String>>,
    model: Option<String>,
    reasoning_effort: Option<ReasoningEffortLevel>,
}

#[derive(Debug, Serialize)]
struct SkippedLensOutput {
    id: &'static str,
    title: &'static str,
    reason: String,
}

#[derive(Debug, Default, Serialize)]
struct SpawnedReviewerOutput {
    lens_id: &'static str,
    title: &'static str,
    reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    subagent_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<CanonicalModelSlug>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<ReasoningEffortLevel>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Serialize)]
struct CodeReviewOutput {
    review_group_id: i64,
    selected_lenses: Vec<&'static str>,
    skipped_lenses: Vec<SkippedLensOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    author_model: Option<String>,
    author_model_guidance_ids: Vec<&'static str>,
    detected_language_skills: Vec<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    board_task_key: Option<String>,
    touched_file_count: usize,
    diff_truncated: bool,
    reviewers: Vec<SpawnedReviewerOutput>,
    next_step: &'static str,
}

impl From<CodeReviewResult> for CodeReviewOutput {
    fn from(result: CodeReviewResult) -> Self {
        let skipped_lenses = result
            .skipped_lenses
            .into_iter()
            .map(|item| SkippedLensOutput {
                id: item.id,
                title: item.title,
                reason: item.reason,
            })
            .collect();
        let reviewers = result
            .reviewers
            .into_iter()
            .map(|item| {
                let mut row = SpawnedReviewerOutput {
                    lens_id: item.lens_id,
                    title: item.title,
                    reason: item.reason,
                    ..SpawnedReviewerOutput::default()
                };
                match item.outcome {
                    ReviewerSpawnOutcome::Spawned {
                        subagent_id,
                        status,
                        model,
                        reasoning_effort,
                    } => {
                        row.subagent_id = Some(subagent_id.as_i64());
                        row.status = Some(status.as_str());
                        row.model = Some(model);
                        row.reasoning_effort = Some(reasoning_effort);
                    }
                    ReviewerSpawnOutcome::Failed { error } => {
                        row.error = Some(error);
                    }
                }
                row
            })
            .collect();
        Self {
            review_group_id: result.review_group_id.as_i64(),
            selected_lenses: result.selected_lenses,
            skipped_lenses,
            author_model: result.author_model,
            author_model_guidance_ids: result.author_model_guidance_ids,
            detected_language_skills: result.detected_language_skills,
            board_task_key: result.board_task_key,
            touched_file_count: result.touched_file_count,
            diff_truncated: result.diff_truncated,
            reviewers,
            next_step: NEXT_STEP_MESSAGE,
        }
    }
}

pub(super) fn schema_code_review() -> Value {
    let lenses: Vec<&str> = all_review_lenses().iter().map(|lens| lens.id).collect();
    let efforts: Vec<&str> = ReasoningEffortLevel::ALL
        .iter()
        .map(|effort| effort.as_str())
        .collect();
    json!({
        "type": "object",
        "properties": {
            "focus": {
                "type": "string",
                "description": "Optional specific review focus, risk area, or question for all selected review lenses."
            },
            "base_ref": {
                "type": "string",
                "description": "Optional Git ref or range to diff against (e.g. 'main' or 'HEAD~1..HEAD'). Defaults to uncommitted working tree changes."
            },
            "task_id": {
                "type": "integer",
                "description": "Optional board task ID in this project to provide task description, verbatim snippets, and approved drafts to board-context lenses."
            },
            "author_summary": {
                "type": "string",
                "description": "Optional summary of the change from the author; framed to reviewers as an untrusted claim to verify against raw code."
            },
            "author_model": {
                "type": "string",
                "description": "Optional canonical model slug that authored the code; defaults to the caller's active conversation model."
            },
            "previous_findings": {
                "type": "string",
                "description": "Optional prior review findings for re-review verification rounds."
            },
            "workspace_subdir": {
                "type": "string",
                "description": "Optional relative subdirectory inside the workspace to scope diff inspection and reviewers."
            },
            "lenses": {
                "type": "array",
                "items": { "type": "string", "enum": lenses },
                "description": "Optional explicit subset of review lens IDs to launch instead of automatic selection."
            },
            "model": {
                "type": "string",
                "description": "Optional canonical model slug override for spawned reviewers. Defaults to each lens's configured model role chain (Security for security-privacy, Code Reviewer otherwise)."
            },
            "reasoning_effort": {
                "type": "string",
                "enum": efforts,
                "description": "Optional reasoning effort level override for spawned reviewers."
            }
        },
        "additionalProperties": false
    })
}

pub(super) async fn handle_code_review(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    require_permission(principal, McpPermission::SubagentsManage)?;
    require_permission(principal, McpPermission::GitRead)?;
    let raw_arguments_json =
        extract_allowlisted_json_object(arguments.as_ref(), CODE_REVIEW_ALLOWED_KEYS)
            .map_err(ToolCallError::SerializeInvocationArgs)?;
    let workspace_subdir_explicit = has_json_key(arguments.as_ref(), "workspace_subdir");
    let args: CodeReviewArgs = parse_args(arguments)?;
    let lenses: Option<BTreeSet<String>> = args.lenses.map(|items| {
        items
            .into_iter()
            .map(|item| item.trim().to_owned())
            .collect()
    });
    let request = CodeReviewRequest {
        focus: args.focus,
        base_ref: args.base_ref,
        task_id: args.task_id,
        author_summary: args.author_summary,
        author_model: args.author_model,
        previous_findings: args.previous_findings,
        workspace_subdir: args.workspace_subdir,
        lenses,
        model: args.model,
        reasoning_effort: args.reasoning_effort,
        raw_arguments_json: Some(raw_arguments_json),
        workspace_subdir_explicit,
    };
    let deps = CodeReviewDeps {
        store: ctx.store,
        claim_runtime: &ctx.claim_runtime,
        subagents: ctx.subagents,
        principal,
    };
    let result = run_code_review(deps, request)
        .await
        .map_err(ToolCallError::CodeReview)?;
    let output = CodeReviewOutput::from(result);
    encode_json_result(&output)
}
