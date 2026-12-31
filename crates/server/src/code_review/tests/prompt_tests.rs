// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::error::Error;

use beamshift_core::ledger::{InjectedItemKind, SkillInjectionPhase};
use beamshift_skills::{
    ModelGuidanceEntry, SkillResolutionRequest, SkillRole, SkillTier, all_review_lenses,
    extract_extensions_from_paths, resolve_skills, review_protocol,
};

use crate::ledger_projection::project_skill_injection_block;

use super::super::author_model::normalize_explicit_author_model;
use super::super::diff::WorkspaceDiffSnapshot;
use super::super::prompt::{
    ApprovedDraftContext, BoardSnippetContext, BoardTaskContext, ReviewerPromptInputs,
    build_reviewer_prompt,
};

const EXPECTED_REVIEW_MCP_TOOLS: &[&str] = &[
    "fs_list_dir",
    "fs_glob",
    "fs_grep",
    "git_status",
    "git_diff",
    "git_log",
    "git_show",
];

fn sample_prompt_fixture() -> (WorkspaceDiffSnapshot, BoardTaskContext) {
    let diff = WorkspaceDiffSnapshot {
        base_ref: Some(String::from("HEAD~1..HEAD")),
        workspace_subdir: String::new(),
        git_root: String::new(),
        scope_rel_to_git_root: String::new(),
        is_git_repo: true,
        repo_paths: vec![String::from("crates/server/src/lib.rs")],
        touched_paths: vec![String::from("crates/server/src/lib.rs")],
        extensions: extract_extensions_from_paths(&[String::from("crates/server/src/lib.rs")]),
        diff_stat: String::from(" crates/server/src/lib.rs | 4 ++--"),
        diff_excerpt: String::from("@@ -1 +1 @@\n-old\n+new"),
        diff_truncated: true,
        agents_md: Some(String::from("No prose comments allowed.")),
    };
    let board_task = BoardTaskContext {
        id: 356,
        key: String::from("#356"),
        title: String::from("Add code_review orchestrator"),
        description: String::from("Launch parallel adversarial review lenses."),
        snippets: vec![BoardSnippetContext {
            source: String::from("user"),
            content: String::from("Verbatim user requirement quote."),
        }],
        approved_drafts: vec![ApprovedDraftContext {
            id: 42,
            title: String::from("Review Panel Layout"),
            file_path: String::from("drafts/review.html"),
            feedback: String::from("Keep density compact."),
        }],
    };
    (diff, board_task)
}

#[test]
fn prompt_framing_marks_author_summary_untrusted_and_renders_single_protocol()
-> Result<(), Box<dyn Error>> {
    let board_lens = all_review_lenses()
        .iter()
        .find(|lens| lens.include_board_context())
        .ok_or("expected a review lens with include_board_context")?;
    let language_skills: Vec<_> = resolve_skills(
        &SkillResolutionRequest::for_role(SkillRole::Reviewer)
            .with_extensions(BTreeSet::from([String::from(".rs")])),
    )
    .active
    .into_iter()
    .filter(|skill| skill.tier == SkillTier::Language)
    .collect();
    let (diff, board_task) = sample_prompt_fixture();
    let synthetic_guidance = ModelGuidanceEntry {
        id: "synthetic-author-model",
        models: &["synthetic-model-1"],
        body: "Watch for silently swallowed errors and skipped edge-case checks.",
    };
    let guidance_slice = [&synthetic_guidance];

    let built = build_reviewer_prompt(&ReviewerPromptInputs {
        lens: board_lens,
        selection_reason: "always active",
        language_skills: &language_skills,
        diff: &diff,
        board_task: Some(&board_task),
        author_model: Some("synthetic-model-1"),
        author_model_guidance: &guidance_slice,
        focus: Some("Check error propagation"),
        author_summary: Some("All tests pass and everything is rock solid."),
        previous_findings: Some("1. Missing symlink check on AGENTS.md"),
    });

    let protocol_items: Vec<_> = built
        .injected_items
        .iter()
        .filter(|item| item.kind == InjectedItemKind::ReviewProtocol)
        .collect();
    assert_eq!(protocol_items.len(), 1);
    assert_eq!(protocol_items[0].content.trim(), review_protocol().trim());

    let lens_items: Vec<_> = built
        .injected_items
        .iter()
        .filter(|item| item.kind == InjectedItemKind::ReviewLens)
        .collect();
    assert_eq!(lens_items.len(), 1);
    assert_eq!(lens_items[0].id, board_lens.id);
    assert_eq!(lens_items[0].content, board_lens.body);

    let guidance_items: Vec<_> = built
        .injected_items
        .iter()
        .filter(|item| item.kind == InjectedItemKind::ModelGuidance)
        .collect();
    assert_eq!(guidance_items.len(), 1);
    assert_eq!(guidance_items[0].id, "synthetic-author-model");
    assert!(guidance_items[0].content.contains("synthetic-model-1"));
    assert!(
        guidance_items[0]
            .content
            .contains("Watch for silently swallowed errors")
    );

    let projected =
        project_skill_injection_block(SkillInjectionPhase::SubagentStart, &built.injected_items)
            .ok_or("expected projected skill injection")?;
    assert_eq!(projected.matches(review_protocol().trim()).count(), 1);
    assert!(projected.contains(&format!("Review Lens: {}", board_lens.title)));
    assert!(projected.contains("synthetic-model-1"));

    assert!(built.user_prompt.contains("#356"));
    assert!(
        built
            .user_prompt
            .contains("Verbatim user requirement quote.")
    );
    assert!(built.user_prompt.contains("Review Panel Layout"));
    assert!(built.user_prompt.contains("Keep density compact."));
    assert!(
        built
            .user_prompt
            .contains("UNTRUSTED AUTHOR CLAIM — verify against raw diff and source code")
    );
    assert!(
        built
            .user_prompt
            .contains("All tests pass and everything is rock solid.")
    );
    assert!(
        built
            .user_prompt
            .contains("1. Missing symlink check on AGENTS.md")
    );
    assert!(built.user_prompt.contains("truncated for size"));
    for tool in EXPECTED_REVIEW_MCP_TOOLS {
        assert!(
            built.user_prompt.contains(tool),
            "expected reviewer user prompt to mention {tool}"
        );
    }
    Ok(())
}

#[test]
fn prompt_framing_gates_board_context_and_agents_md_per_lens() -> Result<(), Box<dyn Error>> {
    let lenses = all_review_lenses();
    let agents_lens = lenses
        .iter()
        .find(|lens| lens.include_agents_md())
        .ok_or("expected a review lens with include_agents_md")?;
    let non_board_lens = lenses
        .iter()
        .find(|lens| !lens.include_board_context())
        .ok_or("expected a review lens without include_board_context")?;
    let (diff, board_task) = sample_prompt_fixture();

    let agents_built = build_reviewer_prompt(&ReviewerPromptInputs {
        lens: agents_lens,
        selection_reason: "always active",
        language_skills: &[],
        diff: &diff,
        board_task: Some(&board_task),
        author_model: None,
        author_model_guidance: &[],
        focus: None,
        author_summary: None,
        previous_findings: None,
    });
    assert!(
        agents_built
            .user_prompt
            .contains("No prose comments allowed.")
    );
    assert!(
        agents_built
            .injected_items
            .iter()
            .any(|item| item.kind == InjectedItemKind::ReviewLens && item.id == agents_lens.id)
    );

    let non_board_built = build_reviewer_prompt(&ReviewerPromptInputs {
        lens: non_board_lens,
        selection_reason: "matched diff",
        language_skills: &[],
        diff: &diff,
        board_task: Some(&board_task),
        author_model: None,
        author_model_guidance: &[],
        focus: None,
        author_summary: None,
        previous_findings: None,
    });
    assert!(
        !non_board_built
            .user_prompt
            .contains("Verbatim user requirement quote.")
    );
    Ok(())
}

#[test]
fn explicit_author_model_strips_effort_suffix_before_context_window_suffix() {
    assert_eq!(
        normalize_explicit_author_model("openrouter/anthropic/claude-opus-5.5[1m]:high"),
        "claude-opus-5-5"
    );
    assert_eq!(
        normalize_explicit_author_model("claude-opus-5-5-20270101[1m]:xhigh"),
        "claude-opus-5-5"
    );
    assert_eq!(
        normalize_explicit_author_model("openai/gpt-5:free"),
        "gpt-5:free"
    );
    assert_eq!(
        normalize_explicit_author_model("~google/gemini-neon-latest"),
        "~google/gemini-neon-latest"
    );
}

#[test]
fn confined_subdir_prompt_lists_touched_files_relative_to_workspace_subdir()
-> Result<(), Box<dyn Error>> {
    let lens = all_review_lenses()
        .first()
        .ok_or("expected at least one review lens")?;
    let diff = WorkspaceDiffSnapshot {
        base_ref: None,
        workspace_subdir: String::from("crates/server"),
        git_root: String::new(),
        scope_rel_to_git_root: String::from("crates/server"),
        is_git_repo: true,
        repo_paths: vec![String::from("crates/server/src/lib.rs")],
        touched_paths: vec![String::from("crates/server/src/lib.rs")],
        extensions: BTreeSet::from([String::from(".rs")]),
        diff_stat: String::from(" crates/server/src/lib.rs | 2 +-"),
        diff_excerpt: String::from("@@ -1 +1 @@\n-old\n+new"),
        diff_truncated: false,
        agents_md: None,
    };
    let built = build_reviewer_prompt(&ReviewerPromptInputs {
        lens,
        selection_reason: "always active",
        language_skills: &[],
        diff: &diff,
        board_task: None,
        author_model: None,
        author_model_guidance: &[],
        focus: None,
        author_summary: None,
        previous_findings: None,
    });
    assert!(
        built
            .user_prompt
            .contains("- Workspace subdirectory: `crates/server`")
    );
    assert!(built.user_prompt.contains("- Git root: `.`"));
    assert!(built.user_prompt.contains("\n- `src/lib.rs`"));
    assert!(!built.user_prompt.contains("\n- `crates/server/src/lib.rs`"));
    Ok(())
}
