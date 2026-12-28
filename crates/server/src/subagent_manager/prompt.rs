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

#[must_use]
pub(super) fn build_subagent_system_prompt(
    role: &str,
    workspace_subdir: &str,
    mounts: SubagentPromptMounts,
    can_spawn_nested: bool,
    skills_section: &str,
) -> String {
    let mut prompt = format!(
        "You are a focused Beamshift subagent assigned the role '{role}'. Complete the delegated task directly in your working directory",
    );
    if !workspace_subdir.is_empty() {
        prompt.push_str(" (workspace subdirectory '");
        prompt.push_str(workspace_subdir);
        prompt.push_str("')");
    }
    prompt.push_str(
        ". When you finish your task, you MUST call `subagent_submit_result` with a concise `summary` and complete `content` containing your full deliverable; calling `subagent_submit_result` permanently closes this subagent session and delivers your summary to your parent. Do not end your turn without calling `subagent_submit_result` once your work is complete. Do not run host commands.",
    );
    if can_spawn_nested {
        prompt.push_str(
            " If you spawn child subagents, you may end your turn while they are running and you will be woken automatically when they finish.",
        );
    }
    if let SubagentPromptMounts::Manager {
        has_git_repo,
        has_project_dir,
    } = mounts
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
    crate::skill_detect::append_markdown_block(prompt, skills_section)
}

#[must_use]
pub(super) fn build_nudge_prompt(nudge_number: u32, max_nudges: u32) -> String {
    format!(
        "Your previous turn ended without calling `subagent_submit_result` (nudge {nudge_number}/{max_nudges}). If your work is finished, call `subagent_submit_result` now with a concise `summary` and your complete `content`. Otherwise, continue your remaining work and call `subagent_submit_result` once finished."
    )
}
