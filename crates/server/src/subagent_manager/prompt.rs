// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;

use beamshift_core::ledger::{Block, BlockPayload, InjectedContextItem, InjectedItemKind, Role};
use beamshift_skills::SkillRole;

use crate::ledger_projection::project_skill_injection_block;
use crate::manager_runner::format_subagent_notification;
use crate::manager_vm::MANAGER_PROJECT_MOUNT_PATH;

pub const MAX_SUBAGENT_NUDGES: u32 = 2;

const REVIEW_PROTOCOL_ITEM_ID: &str = "review-protocol";
const REVIEW_PROTOCOL_ITEM_TITLE: &str = "Review Protocol";

#[derive(Debug, Clone, Copy)]
pub(super) enum SubagentPromptMounts {
    Coding,
    Manager {
        has_git_repo: bool,
        has_project_dir: bool,
    },
}

pub(super) struct SubagentSystemPromptInput<'a> {
    pub(super) role: &'a str,
    pub(super) skill_role: SkillRole,
    pub(super) workspace_subdir: &'a str,
    pub(super) mounts: SubagentPromptMounts,
    pub(super) can_spawn_nested: bool,
    pub(super) read_only: bool,
    pub(super) vcs_summary: Option<&'a str>,
}

#[must_use]
pub(super) fn build_subagent_system_prompt(input: &SubagentSystemPromptInput<'_>) -> String {
    let mut prompt = format!(
        "You are a focused Beamshift subagent assigned the role '{}'. Complete the delegated task directly in your working directory",
        input.role,
    );
    if !input.workspace_subdir.is_empty() {
        prompt.push_str(" (workspace subdirectory '");
        prompt.push_str(input.workspace_subdir);
        prompt.push_str("')");
    }
    prompt.push_str(
        ". When you finish your task, you MUST call `subagent_submit_result` with a concise `summary` and complete `content` containing your full deliverable; calling `subagent_submit_result` permanently closes this subagent session and delivers your summary to your parent. Do not end your turn without calling `subagent_submit_result` once your work is complete. Do not run host commands.",
    );
    if input.skill_role == SkillRole::LowLevelEngineering {
        prompt.push_str(
            " Focus strictly on implementing the specified low-level details accurately within the interfaces and boundaries defined by your parent. Do not redesign architecture, reorganize modules, or invent new API structure. If the requested low-level mechanics conflict with the given interfaces or architecture, flag the architectural mismatch back to your parent instead of restructuring the design yourself.",
        );
    }
    if input.read_only {
        prompt.push_str(
            " You are running in strict read-only mode: inspect files (via read-only `fs_list_dir`, `fs_glob`, `fs_grep` MCP tools when available), git state (via read-only `git_status`, `git_diff`, `git_log`, `git_show` MCP tools when available), and board items read-only, and do not modify files, run mutating commands, or perform write operations.",
        );
    }
    if input.can_spawn_nested {
        prompt.push_str(
            " If you spawn child subagents, you may end your turn while they are running and you will be woken automatically when they finish.",
        );
    }
    if let SubagentPromptMounts::Manager {
        has_git_repo,
        has_project_dir,
    } = input.mounts
    {
        if has_project_dir {
            prompt.push_str(" A read-only view of the project's local working tree is mounted at ");
            prompt.push_str(MANAGER_PROJECT_MOUNT_PATH);
            prompt.push_str("; inspect source files there read-only.");
        }
        if has_git_repo {
            prompt.push_str(
                " A read-only Git mirror of the project repository is mounted at /repo.git; inspect code or history with read-only git commands against it.",
            );
        }
    }
    if let Some(vcs) = input.vcs_summary.map(str::trim).filter(|s| !s.is_empty()) {
        prompt.push(' ');
        prompt.push_str(vcs);
    }
    prompt
}

#[must_use]
pub(crate) fn review_protocol_injection_item() -> InjectedContextItem {
    InjectedContextItem {
        id: String::from(REVIEW_PROTOCOL_ITEM_ID),
        title: String::from(REVIEW_PROTOCOL_ITEM_TITLE),
        kind: InjectedItemKind::ReviewProtocol,
        content: beamshift_skills::review_protocol().to_owned(),
    }
}

#[must_use]
pub(super) fn deduplicate_injected_items(
    items: Vec<InjectedContextItem>,
) -> Vec<InjectedContextItem> {
    let mut seen = BTreeSet::new();
    let mut deduped = Vec::with_capacity(items.len());
    for item in items {
        if seen.insert((item.kind, item.id.clone())) {
            deduped.push(item);
        }
    }
    deduped
}

#[must_use]
pub(super) fn project_subagent_initial_turn_prompt(blocks: &[Block]) -> String {
    let mut parts = Vec::new();
    for block in blocks {
        match &block.payload {
            BlockPayload::SkillInjection { phase, items } => {
                if let Some(projected) = project_skill_injection_block(*phase, items) {
                    parts.push(projected);
                }
            }
            BlockPayload::Text {
                role: Role::User,
                content,
                ..
            } => {
                let trimmed = content.trim();
                if !trimmed.is_empty() {
                    parts.push(trimmed.to_owned());
                }
            }
            _ => {}
        }
    }
    parts.join("\n\n")
}

#[must_use]
pub(super) fn project_subagent_steering_blocks(blocks: &[Block]) -> String {
    let mut parts = Vec::new();
    for block in blocks {
        match &block.payload {
            BlockPayload::SubagentNotification {
                subagent_id,
                role,
                status,
                summary,
                notified_at,
            } => {
                parts.push(format_subagent_notification(
                    *subagent_id,
                    role,
                    *status,
                    summary,
                    *notified_at,
                ));
            }
            BlockPayload::SkillInjection { phase, items } => {
                if let Some(projected) = project_skill_injection_block(*phase, items) {
                    parts.push(projected);
                }
            }
            BlockPayload::Text {
                role: Role::User,
                content,
                ..
            } => {
                let trimmed = content.trim();
                if !trimmed.is_empty() {
                    parts.push(trimmed.to_owned());
                }
            }
            _ => {}
        }
    }
    parts.join("\n\n")
}

#[must_use]
pub(super) fn build_nudge_prompt(nudge_number: u32, max_nudges: u32) -> String {
    format!(
        "Your previous turn ended without calling `subagent_submit_result` (nudge {nudge_number}/{max_nudges}). If your work is finished, call `subagent_submit_result` now with a concise `summary` and your complete `content`. Otherwise, continue your remaining work and call `subagent_submit_result` once finished."
    )
}

#[cfg(test)]
mod tests {
    use beamshift_skills::SkillRole;

    use super::{SubagentPromptMounts, SubagentSystemPromptInput, build_subagent_system_prompt};

    #[test]
    fn read_only_subagent_system_prompt_mentions_fs_and_git_mcp_tools() {
        let prompt = build_subagent_system_prompt(&SubagentSystemPromptInput {
            role: "reviewer",
            skill_role: SkillRole::Reviewer,
            workspace_subdir: "",
            mounts: SubagentPromptMounts::Coding,
            can_spawn_nested: false,
            read_only: true,
            vcs_summary: None,
        });
        for tool in [
            "fs_list_dir",
            "fs_glob",
            "fs_grep",
            "git_status",
            "git_diff",
            "git_log",
            "git_show",
        ] {
            assert!(
                prompt.contains(tool),
                "expected read-only subagent prompt to mention {tool}"
            );
        }
        assert!(!prompt.contains("Do not redesign architecture"));
    }

    #[test]
    fn low_level_engineering_system_prompt_enforces_detail_scope_and_flags_mismatches() {
        let prompt = build_subagent_system_prompt(&SubagentSystemPromptInput {
            role: "low-level-ffi",
            skill_role: SkillRole::LowLevelEngineering,
            workspace_subdir: "",
            mounts: SubagentPromptMounts::Coding,
            can_spawn_nested: false,
            read_only: false,
            vcs_summary: None,
        });
        assert!(prompt.contains("Focus strictly on implementing the specified low-level details"));
        assert!(prompt.contains("Do not redesign architecture"));
        assert!(prompt.contains("flag the architectural mismatch back to your parent"));
    }

    #[test]
    fn subagent_system_prompt_includes_workspace_vcs_summary_when_present() {
        let prompt = build_subagent_system_prompt(&SubagentSystemPromptInput {
            role: "explorer",
            skill_role: SkillRole::Reviewer,
            workspace_subdir: "",
            mounts: SubagentPromptMounts::Coding,
            can_spawn_nested: false,
            read_only: true,
            vcs_summary: Some(
                "Workspace VCS topology: RepoManifest (.repo/manifests/default.xml, 42 repositories; pass a repo-relative `path` to `git_*` tools; sample paths: frameworks/base).",
            ),
        });
        assert!(prompt.contains("RepoManifest"));
        assert!(prompt.contains("42 repositories"));
        assert!(prompt.contains("frameworks/base"));
    }
}
