// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::board::{ProjectBoard, Task, TaskId};
use beamshift_core::board_draft::{DraftStatus, DraftTarget};
use beamshift_core::ledger::{InjectedContextItem, InjectedItemKind};
use beamshift_core::mcp_auth::{McpPrincipal, McpSubject};
use beamshift_core::project::ProjectId;
use beamshift_core::subagent_invocation::CodeReviewTaskSource;
use beamshift_core::task_claim::TaskClaim;
use beamshift_skills::{
    ModelGuidanceEntry, ReviewLensEntry, SkillEntry, SkillResolutionRequest, SkillRole, SkillTier,
    resolve_skills,
};

use crate::ledger_projection::build_skill_injection_items;
use crate::mcp_tools::scope::{TaskScopeInfo, index_task_scopes, is_task_authorized_in_snapshot};
use crate::subagent_manager::review_protocol_injection_item;

use super::CodeReviewRequest;
use super::diff::WorkspaceDiffSnapshot;

#[must_use]
pub(crate) fn select_claimed_or_scoped_task<'a>(
    board: &'a ProjectBoard,
    claims: &[TaskClaim],
    principal: &McpPrincipal,
    parent_subject: Option<&McpSubject>,
) -> Option<(&'a Task, CodeReviewTaskSource)> {
    let tasks_by_id = index_task_scopes(&board.tasks, &principal.project_id);
    let subjects = [Some(&principal.sub), parent_subject];
    for subject in subjects.into_iter().flatten() {
        let claimed = claims
            .iter()
            .filter(|c| c.owner_subject == *subject)
            .filter_map(|c| {
                board
                    .tasks
                    .iter()
                    .find(|t| {
                        t.id == c.task_id
                            && is_task_authorized_in_snapshot(
                                TaskScopeInfo::from_task(t, &principal.project_id),
                                principal,
                                &tasks_by_id,
                            )
                    })
                    .map(|task| ((c.claimed_at, c.task_id), task))
            })
            .max_by_key(|(key, _)| *key)
            .map(|(_, task)| (task, CodeReviewTaskSource::ActiveClaim));
        if claimed.is_some() {
            return claimed;
        }
    }
    principal.scoped_task_id.and_then(|scoped_id| {
        board
            .tasks
            .iter()
            .find(|t| {
                t.id == scoped_id
                    && is_task_authorized_in_snapshot(
                        TaskScopeInfo::from_task(t, &principal.project_id),
                        principal,
                        &tasks_by_id,
                    )
            })
            .map(|task| (task, CodeReviewTaskSource::ParentScopedTask))
    })
}

#[must_use]
pub(crate) fn find_authorized_task<'a>(
    board: &'a ProjectBoard,
    task_id: TaskId,
    principal: &McpPrincipal,
) -> Option<&'a Task> {
    let tasks_by_id = index_task_scopes(&board.tasks, &principal.project_id);
    board.tasks.iter().find(|t| {
        t.id == task_id
            && is_task_authorized_in_snapshot(
                TaskScopeInfo::from_task(t, &principal.project_id),
                principal,
                &tasks_by_id,
            )
    })
}

#[must_use]
pub(crate) fn build_selection_context_text(
    request: &CodeReviewRequest,
    board_task: Option<&BoardTaskContext>,
) -> String {
    let task_parts = board_task
        .map(|task| [task.title.as_str(), task.description.as_str()])
        .into_iter()
        .flatten();
    [
        request.focus.as_deref(),
        request.author_summary.as_deref(),
        request.previous_findings.as_deref(),
    ]
    .into_iter()
    .flatten()
    .chain(task_parts)
    .map(str::trim)
    .filter(|text| !text.is_empty())
    .collect::<Vec<_>>()
    .join("\n\n")
}

#[must_use]
pub(crate) fn detect_language_skills(diff: &WorkspaceDiffSnapshot) -> Vec<&'static SkillEntry> {
    resolve_skills(
        &SkillResolutionRequest::for_role(SkillRole::Reviewer)
            .with_extensions(diff.extensions.clone())
            .with_repo_paths(diff.repo_paths.clone())
            .with_touched_paths(diff.touched_paths.clone()),
    )
    .active
    .into_iter()
    .filter(|skill| skill.tier == SkillTier::Language)
    .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BoardSnippetContext {
    pub(crate) source: String,
    pub(crate) content: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApprovedDraftContext {
    pub(crate) id: i64,
    pub(crate) title: String,
    pub(crate) file_path: String,
    pub(crate) feedback: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BoardTaskContext {
    pub(crate) id: i64,
    pub(crate) key: String,
    pub(crate) title: String,
    pub(crate) description: String,
    pub(crate) snippets: Vec<BoardSnippetContext>,
    pub(crate) approved_drafts: Vec<ApprovedDraftContext>,
}

impl BoardTaskContext {
    #[must_use]
    pub(crate) fn from_board_task(
        board: &ProjectBoard,
        task: &Task,
        project_id: &ProjectId,
        include_drafts: bool,
    ) -> Self {
        let snippets = board
            .task_snippets
            .iter()
            .filter(|s| s.task_id == task.id && s.project_id == *project_id)
            .map(|s| BoardSnippetContext {
                source: s.source.clone(),
                content: s.content.clone(),
            })
            .collect();
        let approved_drafts = if include_drafts {
            board
                .drafts
                .iter()
                .filter(|d| {
                    d.project_id == *project_id
                        && d.target == DraftTarget::Task(task.id)
                        && d.status == DraftStatus::Approved
                })
                .map(|d| ApprovedDraftContext {
                    id: d.id.as_i64(),
                    title: d.title.clone(),
                    file_path: d.file_path.clone(),
                    feedback: d.feedback.clone(),
                })
                .collect()
        } else {
            Vec::new()
        };
        Self {
            id: task.id.as_i64(),
            key: task.display_key(),
            title: task.title.clone(),
            description: task.description.clone(),
            snippets,
            approved_drafts,
        }
    }
}

pub(crate) struct ReviewPromptContext<'a> {
    pub(crate) request: &'a CodeReviewRequest,
    pub(crate) language_skills: &'a [&'a SkillEntry],
    pub(crate) diff: &'a WorkspaceDiffSnapshot,
    pub(crate) board_task: Option<&'a BoardTaskContext>,
    pub(crate) author_model: Option<&'a str>,
    pub(crate) author_model_guidance: &'a [&'a ModelGuidanceEntry],
}

impl ReviewPromptContext<'_> {
    #[must_use]
    pub(crate) fn build_for_lens(
        &self,
        lens: &ReviewLensEntry,
        selection_reason: &str,
    ) -> BuiltReviewerPrompt {
        build_reviewer_prompt(&ReviewerPromptInputs {
            lens,
            selection_reason,
            language_skills: self.language_skills,
            diff: self.diff,
            board_task: self.board_task,
            author_model: self.author_model,
            author_model_guidance: self.author_model_guidance,
            focus: self.request.focus.as_deref(),
            author_summary: self.request.author_summary.as_deref(),
            previous_findings: self.request.previous_findings.as_deref(),
        })
    }
}

pub(crate) struct ReviewerPromptInputs<'a> {
    pub(crate) lens: &'a ReviewLensEntry,
    pub(crate) selection_reason: &'a str,
    pub(crate) language_skills: &'a [&'a SkillEntry],
    pub(crate) diff: &'a WorkspaceDiffSnapshot,
    pub(crate) board_task: Option<&'a BoardTaskContext>,
    pub(crate) author_model: Option<&'a str>,
    pub(crate) author_model_guidance: &'a [&'a ModelGuidanceEntry],
    pub(crate) focus: Option<&'a str>,
    pub(crate) author_summary: Option<&'a str>,
    pub(crate) previous_findings: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BuiltReviewerPrompt {
    pub(crate) injected_items: Vec<InjectedContextItem>,
    pub(crate) user_prompt: String,
}

#[must_use]
pub(crate) fn build_reviewer_prompt(inputs: &ReviewerPromptInputs<'_>) -> BuiltReviewerPrompt {
    BuiltReviewerPrompt {
        injected_items: build_injected_items(inputs),
        user_prompt: build_user_prompt(inputs),
    }
}

fn build_injected_items(inputs: &ReviewerPromptInputs<'_>) -> Vec<InjectedContextItem> {
    let mut items = Vec::new();
    items.push(review_protocol_injection_item());
    items.push(InjectedContextItem {
        id: inputs.lens.id.to_owned(),
        title: inputs.lens.title.to_owned(),
        kind: InjectedItemKind::ReviewLens,
        content: inputs.lens.body.to_owned(),
    });

    if inputs.lens.include_language_skills() && !inputs.language_skills.is_empty() {
        items.extend(build_skill_injection_items(inputs.language_skills));
    }

    for entry in inputs.author_model_guidance {
        let trimmed_body = entry.body.trim();
        if !trimmed_body.is_empty() {
            items.push(InjectedContextItem {
                id: entry.id.to_owned(),
                title: entry.id.to_owned(),
                kind: InjectedItemKind::ModelGuidance,
                content: render_author_model_watchpoint_body(inputs.author_model, trimmed_body),
            });
        }
    }

    items
}

fn build_user_prompt(inputs: &ReviewerPromptInputs<'_>) -> String {
    let mut out = format!(
        "# Code Review Assignment: {} (`{}`)\n\nSelection reason: {}\nInspect the raw diff and underlying source files read-only. You can explore the workspace using the read-only filesystem MCP tools (`fs_list_dir`, `fs_glob`, `fs_grep`) and inspect Git state directly using the read-only Git MCP tools (`git_status`, `git_diff`, `git_log`, `git_show`) for full file diffs, truncated hunks, commit history, and file revisions without shell access. Submit your structured findings via `subagent_submit_result`.",
        inputs.lens.title,
        inputs.lens.id,
        inputs.selection_reason.trim()
    );
    append_diff_scope(&mut out, inputs.diff);
    if inputs.lens.include_board_context()
        && let Some(task) = inputs.board_task
    {
        out.push_str("\n\n");
        out.push_str(&render_board_task_context(task));
    }
    if inputs.lens.include_agents_md()
        && let Some(agents_md) = inputs.diff.agents_md.as_deref()
    {
        append_optional_section(&mut out, "## Repository AGENTS.md", Some(agents_md));
    }
    append_optional_section(&mut out, "## Review Focus", inputs.focus);
    append_touched_files(&mut out, inputs.diff);
    append_fenced_section(&mut out, "## Diff Stat", "text", &inputs.diff.diff_stat);
    append_diff_excerpt(&mut out, inputs.diff);
    append_author_summary(&mut out, inputs.author_summary);
    append_previous_findings(&mut out, inputs.previous_findings);
    out
}

fn render_board_task_context(task: &BoardTaskContext) -> String {
    let mut out = format!(
        "## Active Board Task Context\n\nTask: {} (ID {}) — {}",
        task.key,
        task.id,
        task.title.trim()
    );
    if !task.description.trim().is_empty() {
        out.push_str("\n\n### Task Description\n\n");
        out.push_str(task.description.trim());
    }
    if !task.snippets.is_empty() {
        out.push_str("\n\n### Verbatim User Snippets\n");
        for snippet in &task.snippets {
            out.push('\n');
            if !snippet.source.trim().is_empty() {
                out.push_str("Source: ");
                out.push_str(snippet.source.trim());
                out.push('\n');
            }
            out.push_str("```text\n");
            out.push_str(snippet.content.trim_end());
            out.push_str("\n```\n");
        }
    }
    if !task.approved_drafts.is_empty() {
        out.push_str("\n\n### Approved Design Drafts\n");
        for draft in &task.approved_drafts {
            out.push_str("\n- Draft #");
            out.push_str(&draft.id.to_string());
            out.push_str(": ");
            out.push_str(draft.title.trim());
            if !draft.file_path.trim().is_empty() {
                out.push_str(" (`");
                out.push_str(draft.file_path.trim());
                out.push_str("`)");
            }
            if !draft.feedback.trim().is_empty() {
                out.push_str("\n  Feedback: ");
                out.push_str(draft.feedback.trim());
            }
        }
    }
    out
}

fn render_author_model_watchpoint_body(author_model: Option<&str>, body: &str) -> String {
    let mut out = String::new();
    match author_model.map(str::trim).filter(|slug| !slug.is_empty()) {
        Some(slug) => {
            out.push_str("Authoring model: `");
            out.push_str(slug);
            out.push_str("`.\n");
        }
        None => {
            out.push_str("Authoring model guidance applies to the code under review.\n");
        }
    }
    out.push_str(
        "Actively audit the diff and surrounding files for the known failure modes below.\n\n",
    );
    out.push_str(body);
    out
}

fn append_diff_scope(out: &mut String, diff: &WorkspaceDiffSnapshot) {
    out.push_str("\n\n## Diff Scope\n\n");
    match diff.base_ref.as_deref() {
        Some(base_ref) => {
            out.push_str("- Base ref: `");
            out.push_str(base_ref);
            out.push('`');
        }
        None if diff.is_git_repo => {
            out.push_str(
                "- Scope: uncommitted working tree changes (staged, unstaged, and untracked files)",
            );
        }
        None => {
            out.push_str("- Scope: workspace directory snapshot (not a Git repository)");
        }
    }
    if !diff.workspace_subdir.is_empty() {
        out.push_str("\n- Workspace subdirectory: `");
        out.push_str(&diff.workspace_subdir);
        out.push('`');
    }
    if diff.is_git_repo && (!diff.git_root.is_empty() || !diff.scope_rel_to_git_root.is_empty()) {
        let git_root_display = if diff.git_root.is_empty() {
            "."
        } else {
            diff.git_root.as_str()
        };
        out.push_str("\n- Git root: `");
        out.push_str(git_root_display);
        out.push('`');
        if !diff.scope_rel_to_git_root.is_empty() {
            out.push_str(" (review scope within repo: `");
            out.push_str(&diff.scope_rel_to_git_root);
            out.push_str("`; touched paths below are relative to your workspace subdirectory)");
        }
    }
}

fn append_touched_files(out: &mut String, diff: &WorkspaceDiffSnapshot) {
    out.push_str("\n\n## Touched Files\n\n");
    if diff.touched_paths.is_empty() {
        out.push_str(
            "No modified or untracked files were reported in the diff scope. Inspect the workspace directly read-only.",
        );
        return;
    }
    for (idx, path) in diff.touched_paths.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str("- `");
        out.push_str(diff.scope_relative_path(path));
        out.push('`');
    }
}

fn append_diff_excerpt(out: &mut String, diff: &WorkspaceDiffSnapshot) {
    if diff.diff_excerpt.trim().is_empty() {
        return;
    }
    out.push_str("\n\n## Diff Excerpt\n\n");
    if diff.diff_truncated {
        out.push_str(
            "Note: This diff excerpt was truncated for size. Use `git_diff` (scoped by `path`) and inspect the full touched files read-only before finalizing findings.\n\n",
        );
    }
    out.push_str("```diff\n");
    out.push_str(diff.diff_excerpt.trim_end());
    out.push_str("\n```");
}

fn append_author_summary(out: &mut String, author_summary: Option<&str>) {
    let Some(summary) = author_summary
        .map(str::trim)
        .filter(|text| !text.is_empty())
    else {
        return;
    };
    out.push_str("\n\n## Author Summary (UNTRUSTED AUTHOR CLAIM)\n\n");
    out.push_str(
        "UNTRUSTED AUTHOR CLAIM — verify against raw diff and source code. Treat every claim below as unverified until confirmed directly in the repository:\n\n",
    );
    out.push_str(summary);
}

fn append_previous_findings(out: &mut String, previous_findings: Option<&str>) {
    let Some(findings) = previous_findings
        .map(str::trim)
        .filter(|text| !text.is_empty())
    else {
        return;
    };
    out.push_str("\n\n## Previous Findings (Re-Review Verification)\n\n");
    out.push_str(
        "Verify whether each finding below was actually fixed, partially fixed, regressed, or still present, and report any newly introduced defects:\n\n",
    );
    out.push_str(findings);
}

fn append_optional_section(out: &mut String, heading: &str, body: Option<&str>) {
    let Some(trimmed) = body.map(str::trim).filter(|text| !text.is_empty()) else {
        return;
    };
    out.push_str("\n\n");
    out.push_str(heading);
    out.push_str("\n\n");
    out.push_str(trimmed);
}

fn append_fenced_section(out: &mut String, heading: &str, lang: &str, body: &str) {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return;
    }
    out.push_str("\n\n");
    out.push_str(heading);
    out.push_str("\n\n```");
    out.push_str(lang);
    out.push('\n');
    out.push_str(trimmed);
    out.push_str("\n```");
}
