// SPDX-License-Identifier: AGPL-3.0-only

use crate::manager_vm::MANAGER_PROJECT_MOUNT_PATH;

pub const MAX_SUBAGENT_NUDGES: u32 = 2;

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
    pub(super) workspace_subdir: &'a str,
    pub(super) mounts: SubagentPromptMounts,
    pub(super) can_spawn_nested: bool,
    pub(super) read_only: bool,
    pub(super) include_review_protocol: bool,
    pub(super) skills_section: &'a str,
    pub(super) extra_system_prompt: Option<&'a str>,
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
    if input.read_only {
        prompt.push_str(
            " You are running in strict read-only mode: inspect files, git state (via read-only `git_status`, `git_diff`, `git_log`, `git_show` MCP tools when available), and board items read-only, and do not modify files, run mutating commands, or perform write operations.",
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
    let prompt = crate::skill_detect::append_markdown_block(prompt, input.skills_section);
    let prompt = if input.include_review_protocol {
        let protocol_block = format!(
            "# Review Protocol\n\n{}",
            beamshift_skills::review_protocol()
        );
        crate::skill_detect::append_markdown_block(prompt, &protocol_block)
    } else {
        prompt
    };
    match input.extra_system_prompt {
        Some(extra) => crate::skill_detect::append_markdown_block(prompt, extra),
        None => prompt,
    }
}

#[must_use]
pub(super) fn build_nudge_prompt(nudge_number: u32, max_nudges: u32) -> String {
    format!(
        "Your previous turn ended without calling `subagent_submit_result` (nudge {nudge_number}/{max_nudges}). If your work is finished, call `subagent_submit_result` now with a concise `summary` and your complete `content`. Otherwise, continue your remaining work and call `subagent_submit_result` once finished."
    )
}
