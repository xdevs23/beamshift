// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;

use crate::review::{render_review_lens_prompt_with_protocol, select_review_lenses_from};
use crate::{
    BUILTIN_SKILLS, ReviewLensContext, ReviewLensEntry, ReviewLensSelectionRequest, SkillDelivery,
    SkillEntry, SkillRole, SkillTier, all_review_lenses, review_protocol, select_review_lenses,
};

const TEST_LENSES: &[ReviewLensEntry] = &[
    ReviewLensEntry {
        id: "always-lens",
        title: "Always Lens",
        description: "Always runs",
        always: true,
        require_touched_surface: false,
        context: ReviewLensContext {
            include_language_skills: false,
            include_board_context: true,
            include_agents_md: true,
        },
        extensions: &[],
        path_patterns: &[],
        signal_terms: &[],
        body: "ALWAYS_LENS_BODY",
    },
    ReviewLensEntry {
        id: "code-lens",
        title: "Code Lens",
        description: "Matches code extensions or code signals",
        always: false,
        require_touched_surface: false,
        context: ReviewLensContext {
            include_language_skills: true,
            include_board_context: false,
            include_agents_md: false,
        },
        extensions: &[".rs"],
        path_patterns: &["*auth*"],
        signal_terms: &["oauth", "access control"],
        body: "CODE_LENS_BODY",
    },
    ReviewLensEntry {
        id: "surface-lens",
        title: "Surface Lens",
        description: "Matches UI surface extensions, paths, or gated signals",
        always: false,
        require_touched_surface: true,
        context: ReviewLensContext {
            include_language_skills: false,
            include_board_context: false,
            include_agents_md: false,
        },
        extensions: &[".css", ".tsx"],
        path_patterns: &["web/"],
        signal_terms: &["microcopy", "tailwind"],
        body: "SURFACE_LENS_BODY",
    },
];

const TEST_LANG_SKILL: SkillEntry = SkillEntry {
    id: "lang-rs",
    title: "Rust Rules",
    description: "Rust language rules",
    delivery: SkillDelivery::Auto,
    tier: SkillTier::Language,
    roles: &[SkillRole::Reviewer],
    default_for_roles: &[],
    actions: &[],
    extensions: &[".rs"],
    repo_path_patterns: &[],
    touched_path_patterns: &[],
    signal_terms: &[],
    body: "LANG_RUST_BODY",
};

#[test]
fn clean_tree_falls_back_to_repo_paths_and_normalizes_extensions() {
    let selection = select_review_lenses_from(
        TEST_LENSES,
        &ReviewLensSelectionRequest {
            touched_paths: Vec::new(),
            repo_paths: vec![String::from("web/styles/theme.css")],
            extensions: [String::from("RS")].into_iter().collect(),
            context_text: String::new(),
            requested_lenses: None,
        },
    );
    let ids: Vec<&str> = selection
        .selected
        .iter()
        .map(|item| item.entry.id)
        .collect();
    assert_eq!(ids, vec!["always-lens", "code-lens", "surface-lens"]);
    assert!(selection.skipped.is_empty());
    assert!(
        selection
            .selected
            .iter()
            .all(|item| !item.reason.trim().is_empty())
    );
}

#[test]
fn require_touched_surface_blocks_signal_only_activation_when_touched_files_miss_surface() {
    let backend_project = select_review_lenses_from(
        TEST_LENSES,
        &ReviewLensSelectionRequest {
            touched_paths: vec![String::from("src/notes.txt")],
            repo_paths: vec![String::from("src/notes.txt")],
            extensions: BTreeSet::new(),
            context_text: String::from("Verify oauth microcopy and tailwind text"),
            requested_lenses: None,
        },
    );
    let backend_ids: Vec<&str> = backend_project
        .selected
        .iter()
        .map(|item| item.entry.id)
        .collect();
    assert_eq!(backend_ids, vec!["always-lens", "code-lens"]);
    assert_eq!(backend_project.skipped.len(), 1);
    assert_eq!(backend_project.skipped[0].entry.id, "surface-lens");
    assert!(!backend_project.skipped[0].reason.trim().is_empty());

    let full_stack_backend_diff = select_review_lenses_from(
        TEST_LENSES,
        &ReviewLensSelectionRequest {
            touched_paths: vec![String::from("src/messages.txt")],
            repo_paths: vec![
                String::from("src/messages.txt"),
                String::from("web/app.tsx"),
            ],
            extensions: [String::from(".tsx")].into_iter().collect(),
            context_text: String::from("Update microcopy in error formatter"),
            requested_lenses: None,
        },
    );
    let diff_ids: Vec<&str> = full_stack_backend_diff
        .selected
        .iter()
        .map(|item| item.entry.id)
        .collect();
    assert_eq!(diff_ids, vec!["always-lens"]);
    assert!(
        full_stack_backend_diff
            .skipped
            .iter()
            .any(|item| item.entry.id == "surface-lens")
    );

    let clean_tree_ui_repo = select_review_lenses_from(
        TEST_LENSES,
        &ReviewLensSelectionRequest {
            touched_paths: Vec::new(),
            repo_paths: vec![String::from("web/app.tsx")],
            extensions: BTreeSet::new(),
            context_text: String::from("Update microcopy"),
            requested_lenses: None,
        },
    );
    let clean_ui_ids: Vec<&str> = clean_tree_ui_repo
        .selected
        .iter()
        .map(|item| item.entry.id)
        .collect();
    assert_eq!(clean_ui_ids, vec!["always-lens", "surface-lens"]);

    let clean_tree_backend_repo = select_review_lenses_from(
        TEST_LENSES,
        &ReviewLensSelectionRequest {
            touched_paths: Vec::new(),
            repo_paths: vec![String::from("src/notes.txt")],
            extensions: BTreeSet::new(),
            context_text: String::from("Update microcopy and tailwind"),
            requested_lenses: None,
        },
    );
    let clean_backend_ids: Vec<&str> = clean_tree_backend_repo
        .selected
        .iter()
        .map(|item| item.entry.id)
        .collect();
    assert_eq!(clean_backend_ids, vec!["always-lens"]);
}

#[test]
fn explicit_requested_lenses_preserve_registry_order_and_track_unknowns() {
    let selection = select_review_lenses_from(
        TEST_LENSES,
        &ReviewLensSelectionRequest {
            requested_lenses: Some(
                [
                    String::from("surface-lens"),
                    String::from("always-lens"),
                    String::from("bogus-z"),
                    String::from("bogus-a"),
                ]
                .into_iter()
                .collect(),
            ),
            ..ReviewLensSelectionRequest::default()
        },
    );
    let selected_ids: Vec<&str> = selection
        .selected
        .iter()
        .map(|item| item.entry.id)
        .collect();
    let skipped_ids: Vec<&str> = selection.skipped.iter().map(|item| item.entry.id).collect();
    assert_eq!(selected_ids, vec!["always-lens", "surface-lens"]);
    assert_eq!(skipped_ids, vec!["code-lens"]);
    assert_eq!(
        selection.unknown_requested,
        vec![String::from("bogus-a"), String::from("bogus-z")]
    );
}

#[test]
fn render_review_lens_prompt_respects_include_language_skills_flag() {
    let with_lang = render_review_lens_prompt_with_protocol(
        "TEST_PROTOCOL_BODY",
        &TEST_LENSES[1],
        &[&TEST_LANG_SKILL],
    );
    assert!(with_lang.contains("TEST_PROTOCOL_BODY"));
    assert!(with_lang.contains("CODE_LENS_BODY"));
    assert!(with_lang.contains("LANG_RUST_BODY"));

    let without_lang = render_review_lens_prompt_with_protocol(
        "TEST_PROTOCOL_BODY",
        &TEST_LENSES[2],
        &[&TEST_LANG_SKILL],
    );
    assert!(without_lang.contains("TEST_PROTOCOL_BODY"));
    assert!(without_lang.contains("SURFACE_LENS_BODY"));
    assert!(!without_lang.contains("LANG_RUST_BODY"));
}

#[test]
fn builtin_review_lens_selection_routes_backend_ui_security_and_explicit_requests() {
    assert!(!review_protocol().trim().is_empty());
    assert!(!all_review_lenses().is_empty());
    for lens in all_review_lenses() {
        assert!(!lens.body.trim().is_empty());
        assert!(!lens.description.trim().is_empty());
    }

    let selected_ids = |req: &ReviewLensSelectionRequest| -> BTreeSet<&'static str> {
        select_review_lenses(req)
            .selected
            .into_iter()
            .map(|item| item.entry.id)
            .collect()
    };

    let backend_only_with_ui_context = ReviewLensSelectionRequest {
        touched_paths: vec![String::from("crates/server/src/code_review/mod.rs")],
        repo_paths: vec![
            String::from("crates/server/src/code_review/mod.rs"),
            String::from("crates/web/src/app.rs"),
            String::from("crates/web/style.css"),
        ],
        extensions: [String::from(".rs")].into_iter().collect(),
        context_text: String::from("Review copywriting and UI lens routing in backend code"),
        requested_lenses: None,
    };
    let backend_ui_ctx_selected = selected_ids(&backend_only_with_ui_context);
    assert!(backend_ui_ctx_selected.contains("architecture"));
    assert!(backend_ui_ctx_selected.contains("correctness"));
    assert!(backend_ui_ctx_selected.contains("quality"));
    assert!(backend_ui_ctx_selected.contains("derived-values"));
    assert!(backend_ui_ctx_selected.contains("scope-hygiene"));
    assert!(!backend_ui_ctx_selected.contains("ui-copy"));

    let clean_tree_ui_repo = ReviewLensSelectionRequest {
        touched_paths: Vec::new(),
        repo_paths: vec![
            String::from("crates/server/src/lib.rs"),
            String::from("crates/web/style.css"),
        ],
        extensions: BTreeSet::new(),
        context_text: String::from("Audit UI copywriting consistency"),
        requested_lenses: None,
    };
    let clean_ui_selected = selected_ids(&clean_tree_ui_repo);
    assert!(clean_ui_selected.contains("ui-copy"));

    let touched_ui_file = ReviewLensSelectionRequest {
        touched_paths: vec![String::from("crates/web/style.css")],
        repo_paths: vec![
            String::from("crates/core/src/lib.rs"),
            String::from("crates/web/style.css"),
        ],
        extensions: [String::from(".rs")].into_iter().collect(),
        context_text: String::new(),
        requested_lenses: None,
    };
    let css_selected = selected_ids(&touched_ui_file);
    assert!(css_selected.contains("ui-copy"));
    assert!(css_selected.contains("scope-hygiene"));
    assert!(!css_selected.contains("security-privacy"));

    let auth_sql = ReviewLensSelectionRequest {
        touched_paths: vec![String::from("crates/store/migrations/001_auth.sql")],
        repo_paths: vec![String::from("crates/store/migrations/001_auth.sql")],
        extensions: BTreeSet::new(),
        context_text: String::new(),
        requested_lenses: None,
    };
    let auth_selected = selected_ids(&auth_sql);
    assert!(auth_selected.contains("security-privacy"));
    assert!(auth_selected.contains("scope-hygiene"));
    assert!(!auth_selected.contains("ui-copy"));

    let explicit = select_review_lenses(&ReviewLensSelectionRequest {
        requested_lenses: Some(
            [String::from("scope-hygiene"), String::from("nonexistent")]
                .into_iter()
                .collect(),
        ),
        ..ReviewLensSelectionRequest::default()
    });
    assert_eq!(explicit.selected.len(), 1);
    assert_eq!(explicit.selected[0].entry.id, "scope-hygiene");
    assert_eq!(
        explicit.unknown_requested,
        vec![String::from("nonexistent")]
    );
    assert_eq!(
        explicit.selected.len() + explicit.skipped.len(),
        all_review_lenses().len()
    );
}

#[test]
fn review_lens_context_accessors_are_const_and_match_flags() {
    const {
        assert!(!TEST_LENSES[0].include_language_skills());
        assert!(TEST_LENSES[0].include_board_context());
        assert!(TEST_LENSES[0].include_agents_md());
        assert!(TEST_LENSES[1].include_language_skills());
        assert!(!TEST_LENSES[1].include_board_context());
        assert!(!TEST_LENSES[1].include_agents_md());
    }
}

#[test]
fn code_lenses_inherit_all_language_skill_extensions() {
    let language_exts: BTreeSet<&str> = BUILTIN_SKILLS
        .iter()
        .filter(|skill| skill.tier == SkillTier::Language)
        .flat_map(|skill| skill.extensions.iter().copied())
        .collect();
    assert!(!language_exts.is_empty());
    for expected_ext in [".rs", ".ts", ".py", ".go", ".nix"] {
        assert!(language_exts.contains(expected_ext));
    }

    for lens_id in ["architecture", "correctness", "derived-values", "quality"] {
        let lens = all_review_lenses().iter().find(|entry| entry.id == lens_id);
        assert!(lens.is_some(), "missing lens {lens_id}");
        if let Some(lens) = lens {
            assert!(
                lens.extensions.windows(2).all(|pair| pair[0] < pair[1]),
                "lens {lens_id} extensions must be sorted and deduplicated"
            );
            for ext in &language_exts {
                assert!(
                    lens.extensions.contains(ext),
                    "lens {lens_id} missing inherited language extension {ext}"
                );
            }
        }
    }
}
