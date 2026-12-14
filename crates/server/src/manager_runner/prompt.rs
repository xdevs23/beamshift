// SPDX-License-Identifier: AGPL-3.0-only

use std::path::{Path, PathBuf};

use beamshift_contracts::{ManagerHarnessId, ReasoningEffortLevel};
use beamshift_core::ledger::{Block, BlockId, BlockPayload, Role};
use beamshift_core::manager_catalog::CatalogHarness;
use beamshift_core::project::Project;
use beamshift_ledger::agency::Agency;

use crate::manager_catalog::{
    ConversationConfig, catalog_to_harness, effort_to_wire, harness_from_stored,
    harness_to_catalog, resolve_config,
};
use crate::manager_records::active_conversation_config;

use super::TurnContext;
use super::error::ManagerRunnerError;

pub(super) struct ResolvedTurnConfig {
    pub(super) harness: ManagerHarnessId,
    pub(super) catalog_harness: CatalogHarness,
    pub(super) model: String,
    pub(super) effort: ReasoningEffortLevel,
}

pub(super) enum SessionSeed {
    ContinueNative,
    PriorTranscript,
    HandoffSummary(String),
}

pub(super) fn resolve_turn_config(
    ctx: &TurnContext,
) -> Result<ResolvedTurnConfig, ManagerRunnerError> {
    let pinned_harness = ctx
        .existing_session
        .as_ref()
        .filter(|session| session.harness_session_id.is_some())
        .map(|session| catalog_to_harness(session.harness));
    let config = match active_conversation_config(&ctx.blocks) {
        Some(cfg) => cfg,
        None => resolve_config(&ctx.models, None, pinned_harness, None, None)
            .map_err(|source| ManagerRunnerError::ConfigSelection { source })?,
    };
    let catalog_harness = harness_to_catalog(config.harness)
        .map_err(|source| ManagerRunnerError::ConfigSelection { source })?;
    Ok(ResolvedTurnConfig {
        harness: config.harness,
        catalog_harness,
        model: config.model,
        effort: effort_to_wire(config.reasoning_effort),
    })
}

pub(super) fn resolve_prior_harness_config(
    ctx: &TurnContext,
    harness: ManagerHarnessId,
) -> Option<ResolvedTurnConfig> {
    let catalog_harness = harness_to_catalog(harness).ok()?;
    let prior = ctx
        .blocks
        .iter()
        .rev()
        .find_map(|block| match &block.payload {
            BlockPayload::ConversationConfig {
                harness: stored_harness,
                model,
                reasoning_effort,
            } if harness_from_stored(stored_harness) == harness => Some(ConversationConfig {
                harness,
                model: model.clone(),
                reasoning_effort: *reasoning_effort,
            }),
            _ => None,
        });
    let config = match prior {
        Some(cfg) => resolve_config(
            &ctx.models,
            Some(&cfg),
            Some(harness),
            Some(&cfg.model),
            Some(effort_to_wire(cfg.reasoning_effort)),
        )
        .or_else(|_| resolve_config(&ctx.models, None, Some(harness), None, None))
        .unwrap_or(cfg),
        None => resolve_config(&ctx.models, None, Some(harness), None, None).ok()?,
    };
    Some(ResolvedTurnConfig {
        harness: config.harness,
        catalog_harness,
        model: config.model,
        effort: effort_to_wire(config.reasoning_effort),
    })
}

pub(super) fn resolve_project_git_dir(project: &Project) -> Option<PathBuf> {
    if let Some(managed) = project.managed_git_dir()
        && managed.is_dir()
    {
        return Some(managed.to_path_buf());
    }
    let dot_git = Path::new(&project.root_path).join(".git");
    dot_git.is_dir().then_some(dot_git)
}

pub(super) fn manager_system_prompt(has_git_repo: bool) -> String {
    let base = "You are the Project Manager for this project. Use the Beamshift project board MCP tools to inspect and manage milestones, tasks, comments, requests, and drafts. Do not run host commands or launch subagents.";
    if has_git_repo {
        format!(
            "{base} A read-only Git mirror of the project repository is mounted at /repo.git; inspect code or history with read-only git commands against it."
        )
    } else {
        base.to_owned()
    }
}

pub(super) fn first_trailing_user_block_id(blocks: &[Block]) -> Option<BlockId> {
    let (split_idx, _) = trailing_user_segments(blocks)?;
    blocks.get(split_idx).map(|block| block.id)
}

pub(super) fn build_turn_prompt(blocks: &[Block], seed: &SessionSeed) -> Option<String> {
    let (split_idx, user_segments) = trailing_user_segments(blocks)?;
    let latest_prompt = user_segments.join("\n\n");
    match seed {
        SessionSeed::ContinueNative => Some(latest_prompt),
        SessionSeed::PriorTranscript => {
            let transcript = format_prior_transcript(&blocks[..split_idx]);
            if transcript.is_empty() {
                return Some(latest_prompt);
            }
            Some(format!(
                "Here is the prior conversation history for context:\n\n{transcript}\n\nContinue the conversation and respond to the latest user message:\n\n{latest_prompt}"
            ))
        }
        SessionSeed::HandoffSummary(summary) => Some(format!(
            "This conversation is being handed off from a previous model session. Here is the compacted summary of the earlier conversation:\n\n{summary}\n\nContinue the conversation directly and respond to the latest user message:\n\n{latest_prompt}"
        )),
    }
}

fn trailing_user_segments(blocks: &[Block]) -> Option<(usize, Vec<&str>)> {
    let mut user_segments = Vec::new();
    let mut split_idx = blocks.len();
    for (index, block) in blocks.iter().enumerate().rev() {
        if block.frontier_transparent() {
            continue;
        }
        match &block.payload {
            BlockPayload::Text {
                role: Role::User,
                content,
                ..
            } => {
                user_segments.push(content.as_str());
                split_idx = index;
            }
            _ => break,
        }
    }
    if user_segments.is_empty() {
        return None;
    }
    user_segments.reverse();
    Some((split_idx, user_segments))
}

fn format_prior_transcript(blocks: &[Block]) -> String {
    let mut parts = Vec::new();
    for block in blocks {
        if !block.frontend_visible {
            continue;
        }
        match &block.payload {
            BlockPayload::Text {
                role: Role::User,
                content,
                ..
            } if !content.trim().is_empty() => {
                parts.push(format!("User:\n{}", content.trim()));
            }
            BlockPayload::Text {
                role: Role::Assistant,
                content,
                ..
            } if !content.trim().is_empty() => {
                parts.push(format!("Assistant:\n{}", content.trim()));
            }
            _ => {}
        }
    }
    parts.join("\n\n")
}
