// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::path::Path;

use crate::resolve::{
    resolve_guidance_for_models_from, resolve_model_guidance_from, resolve_skills_from,
};
use crate::{
    BUILTIN_MODEL_GUIDANCE, BUILTIN_SKILLS, ModelGuidanceEntry, SkillAction, SkillDelivery,
    SkillEntry, SkillResolutionRequest, SkillRole, SkillTier, extract_extensions_from_paths,
    find_on_demand_skill_for_role, on_demand_skills_for_role, parse_nul_delimited_paths,
    parse_porcelain_v1_z_touched_paths, render_model_guidance_prompt, render_skills_prompt,
    render_turn_skills_addendum, resolve_skills, role_uses_context_triggers,
    role_uses_language_skills, scan_directory_paths,
};

const TEST_SKILLS: &[SkillEntry] = &[
    SkillEntry {
        id: "univ",
        title: "Universal Rule",
        description: "Always active",
        delivery: SkillDelivery::Auto,
        tier: SkillTier::Universal,
        roles: SkillRole::ALL,
        default_for_roles: &[],
        actions: &[],
        extensions: &[],
        repo_path_patterns: &[],
        touched_path_patterns: &[],
        signal_terms: &[],
        body: "UNIQUE_UNIV_BODY",
    },
    SkillEntry {
        id: "core",
        title: "Core Rule",
        description: "Coding core",
        delivery: SkillDelivery::Auto,
        tier: SkillTier::CodingCore,
        roles: &[SkillRole::Coding, SkillRole::Implementer],
        default_for_roles: &[],
        actions: &[],
        extensions: &[],
        repo_path_patterns: &[],
        touched_path_patterns: &[],
        signal_terms: &[],
        body: "UNIQUE_CORE_BODY",
    },
    SkillEntry {
        id: "lang-rs",
        title: "Rust Rule",
        description: "Rust files",
        delivery: SkillDelivery::Auto,
        tier: SkillTier::Language,
        roles: &[
            SkillRole::Coding,
            SkillRole::Implementer,
            SkillRole::Reviewer,
        ],
        default_for_roles: &[],
        actions: &[],
        extensions: &[".rs"],
        repo_path_patterns: &[],
        touched_path_patterns: &[],
        signal_terms: &[],
        body: "UNIQUE_RUST_BODY",
    },
    SkillEntry {
        id: "scoped-repo",
        title: "Repo Triggered",
        description: "Fires on repo path or action",
        delivery: SkillDelivery::Auto,
        tier: SkillTier::Scoped,
        roles: &[SkillRole::Coding, SkillRole::Implementer],
        default_for_roles: &[],
        actions: &[SkillAction::WritingTests],
        extensions: &[],
        repo_path_patterns: &["tests/", "tests.rs"],
        touched_path_patterns: &[],
        signal_terms: &["regression"],
        body: "UNIQUE_REPO_BODY",
    },
    SkillEntry {
        id: "scoped-touched",
        title: "Touched Triggered",
        description: "Fires on touched path, signal, or designer default",
        delivery: SkillDelivery::Auto,
        tier: SkillTier::Scoped,
        roles: &[
            SkillRole::Designer,
            SkillRole::Coding,
            SkillRole::Implementer,
        ],
        default_for_roles: &[SkillRole::Designer],
        actions: &[SkillAction::DesignUi],
        extensions: &[],
        repo_path_patterns: &[],
        touched_path_patterns: &["*.css", "crates/web/"],
        signal_terms: &["mobile", "access control"],
        body: "UNIQUE_TOUCHED_BODY",
    },
    SkillEntry {
        id: "pm-optional",
        title: "PM Optional",
        description: "Optional PM skill",
        delivery: SkillDelivery::OnDemand,
        tier: SkillTier::Scoped,
        roles: &[SkillRole::ProjectManager],
        default_for_roles: &[],
        actions: &[],
        extensions: &[],
        repo_path_patterns: &[],
        touched_path_patterns: &[],
        signal_terms: &[],
        body: "UNIQUE_OPTIONAL_BODY",
    },
];

const TEST_GUIDANCE: &[ModelGuidanceEntry] = &[
    ModelGuidanceEntry {
        id: "alpha-pro",
        models: &["alpha-5-pro", "alpha-5-max"],
        body: "UNIQUE_ALPHA_BODY",
    },
    ModelGuidanceEntry {
        id: "beta-fast",
        models: &["beta-2"],
        body: "UNIQUE_BETA_BODY",
    },
];

#[test]
fn resolve_skills_enforces_delivery_tiers_roles_triggers_and_explicit_actions() {
    let ids = |entries: &[&SkillEntry]| -> Vec<&'static str> {
        entries.iter().map(|entry| entry.id).collect()
    };

    let coding_plain = resolve_skills_from(
        TEST_SKILLS,
        &SkillResolutionRequest::for_role(SkillRole::Coding),
    );
    assert_eq!(ids(&coding_plain.active), vec!["univ", "core"]);
    assert!(coding_plain.available_on_demand.is_empty());

    let coding_with_repo_and_touched = resolve_skills_from(
        TEST_SKILLS,
        &SkillResolutionRequest::for_role(SkillRole::Coding)
            .with_extensions([String::from(".rs")].into_iter().collect())
            .with_repo_paths(vec![String::from("crates/foo/src/nested/tests.rs")])
            .with_touched_paths(vec![String::from("crates/web/src/app.rs")]),
    );
    assert_eq!(
        ids(&coding_with_repo_and_touched.active),
        vec!["univ", "core", "lang-rs", "scoped-repo", "scoped-touched"]
    );

    let coding_with_signal_word_boundaries = resolve_skills_from(
        TEST_SKILLS,
        &SkillResolutionRequest::for_role(SkillRole::Coding)
            .with_context_text("Check automobile and access_controller"),
    );
    assert_eq!(
        ids(&coding_with_signal_word_boundaries.active),
        vec!["univ", "core"]
    );

    let coding_with_phrase = resolve_skills_from(
        TEST_SKILLS,
        &SkillResolutionRequest::for_role(SkillRole::Coding)
            .with_context_text("Tighten access-control rules"),
    );
    assert_eq!(
        ids(&coding_with_phrase.active),
        vec!["univ", "core", "scoped-touched"]
    );

    let scratch_with_explicit_action = resolve_skills_from(
        TEST_SKILLS,
        &SkillResolutionRequest::for_role(SkillRole::Scratch)
            .with_actions([SkillAction::WritingTests].into_iter().collect()),
    );
    assert_eq!(
        ids(&scratch_with_explicit_action.active),
        vec!["univ", "scoped-repo"]
    );

    let designer = resolve_skills_from(
        TEST_SKILLS,
        &SkillResolutionRequest::for_role(SkillRole::Designer),
    );
    assert_eq!(ids(&designer.active), vec!["univ", "scoped-touched"]);
    assert!(designer.available_on_demand.is_empty());

    let pm = resolve_skills_from(
        TEST_SKILLS,
        &SkillResolutionRequest::for_role(SkillRole::ProjectManager),
    );
    assert_eq!(ids(&pm.active), vec!["univ"]);
    assert_eq!(ids(&pm.available_on_demand), vec!["pm-optional"]);

    let reviewer = resolve_skills_from(
        TEST_SKILLS,
        &SkillResolutionRequest::for_role(SkillRole::Reviewer)
            .with_extensions([String::from(".rs")].into_iter().collect()),
    );
    assert_eq!(ids(&reviewer.active), vec!["univ", "lang-rs"]);
}

#[test]
fn prompt_rendering_includes_full_bodies_and_omits_on_demand_when_empty() {
    let coding = resolve_skills_from(
        TEST_SKILLS,
        &SkillResolutionRequest::for_role(SkillRole::Coding),
    );
    let rendered_coding = render_skills_prompt(&coding);
    assert!(rendered_coding.contains("UNIQUE_UNIV_BODY"));
    assert!(rendered_coding.contains("UNIQUE_CORE_BODY"));
    assert!(!rendered_coding.contains("skill_load"));

    let pm = resolve_skills_from(
        TEST_SKILLS,
        &SkillResolutionRequest::for_role(SkillRole::ProjectManager),
    );
    let rendered_pm = render_skills_prompt(&pm);
    assert!(rendered_pm.contains("UNIQUE_UNIV_BODY"));
    assert!(rendered_pm.contains("skill_load"));
    assert!(rendered_pm.contains("pm-optional"));
    assert!(!rendered_pm.contains("UNIQUE_OPTIONAL_BODY"));

    let addendum = render_turn_skills_addendum(&[&TEST_SKILLS[4]]);
    assert!(addendum.contains("UNIQUE_TOUCHED_BODY"));
    assert!(render_turn_skills_addendum(&[]).is_empty());

    let guidance = resolve_model_guidance_from(TEST_GUIDANCE, "alpha-5-pro");
    assert_eq!(guidance.len(), 1);
    let rendered_guidance = render_model_guidance_prompt(&guidance);
    assert!(rendered_guidance.contains("UNIQUE_ALPHA_BODY"));
}

#[test]
fn subagent_role_classification_handles_compound_and_suffixed_names() {
    for (raw, expected) in [
        ("implementer", SkillRole::Implementer),
        (
            "batch-upload-materialize-implementer",
            SkillRole::Implementer,
        ),
        ("host-cpu-affinity-fixer", SkillRole::Implementer),
        ("fixer-cpu-affinity", SkillRole::Implementer),
        ("review-fixes-implementer", SkillRole::Implementer),
        ("redesign-storage-implementer", SkillRole::Implementer),
        ("rust-implementer-r2", SkillRole::Implementer),
        ("backend-implementer-2", SkillRole::Implementer),
        ("reviewer-architecture", SkillRole::Reviewer),
        ("reviewer-ui-designer", SkillRole::Reviewer),
        ("reviewer-copywriter", SkillRole::Reviewer),
        ("security-reviewer-r2", SkillRole::Reviewer),
        ("security-auditor", SkillRole::Reviewer),
        ("code-review", SkillRole::Reviewer),
        ("code_review", SkillRole::Reviewer),
        ("code-review-architecture", SkillRole::Reviewer),
        ("code-review-r2", SkillRole::Reviewer),
        ("ui-designer-v2", SkillRole::Designer),
        ("copywriter-landing", SkillRole::Copywriter),
        ("quick_mechanical", SkillRole::QuickMechanical),
        ("quick-mechanical-r2", SkillRole::QuickMechanical),
        ("quick-rename", SkillRole::QuickMechanical),
        ("quick-edit", SkillRole::QuickMechanical),
        ("quick-fix", SkillRole::QuickMechanical),
        ("quick-chore", SkillRole::QuickMechanical),
        ("quick-format", SkillRole::QuickMechanical),
        ("quick-title", SkillRole::QuickMechanical),
        ("mechanical", SkillRole::QuickMechanical),
        ("mechanical-cleanup", SkillRole::QuickMechanical),
        ("quick-research", SkillRole::Scratch),
        ("quick-audit", SkillRole::Scratch),
        ("quick-review", SkillRole::Reviewer),
        ("quick", SkillRole::Scratch),
        ("preview-builder", SkillRole::Scratch),
        ("researcher", SkillRole::Scratch),
        ("drafter", SkillRole::Scratch),
    ] {
        assert_eq!(SkillRole::from_subagent_role(raw), expected, "role={raw}");
    }
}

#[test]
fn model_guidance_matches_exact_static_canonical_slugs_and_deduplicates() {
    assert!(resolve_model_guidance_from(TEST_GUIDANCE, "").is_empty());
    assert!(resolve_model_guidance_from(TEST_GUIDANCE, "alpha").is_empty());
    assert!(resolve_model_guidance_from(TEST_GUIDANCE, "alpha-5-pro-extra").is_empty());
    assert!(resolve_model_guidance_from(TEST_GUIDANCE, "ALPHA-5-PRO").is_empty());
    assert_eq!(
        resolve_model_guidance_from(TEST_GUIDANCE, "alpha-5-pro")
            .iter()
            .map(|entry| entry.id)
            .collect::<Vec<_>>(),
        vec!["alpha-pro"]
    );
    assert_eq!(
        resolve_model_guidance_from(TEST_GUIDANCE, "alpha-5-max")
            .iter()
            .map(|entry| entry.id)
            .collect::<Vec<_>>(),
        vec!["alpha-pro"]
    );

    let deduped = resolve_guidance_for_models_from(
        TEST_GUIDANCE,
        ["alpha-5-pro", "alpha-5-max", "unknown-slug", "beta-2"],
    );
    let ids: Vec<&str> = deduped.iter().map(|entry| entry.id).collect();
    assert_eq!(ids, vec!["alpha-pro", "beta-fast"]);
}

#[test]
fn nul_and_porcelain_parsers_handle_truncation_deletions_renames_and_non_utf8() {
    let mut nul_raw = Vec::new();
    nul_raw.extend_from_slice(b"src/lib.rs\0");
    nul_raw.extend_from_slice(&[b'd', b'i', b'r', b'/', 0xff, b'.', b'p', b'y', b'i', 0]);
    nul_raw.extend_from_slice(b"src/app.c");
    let (paths_trunc, exts_trunc) = parse_nul_delimited_paths(&nul_raw, true);
    assert_eq!(paths_trunc, vec!["src/lib.rs"]);
    assert_eq!(
        exts_trunc,
        [String::from(".pyi"), String::from(".rs")]
            .into_iter()
            .collect()
    );

    let mut porcelain = Vec::new();
    porcelain.extend_from_slice(b" M crates/web/app.tsx\0");
    porcelain.extend_from_slice(b"D  removed/old.go\0");
    porcelain.extend_from_slice(b"R  new/dest.kt\0old/source.py\0");
    porcelain.extend_from_slice(b"?? extra/new.mts\0");
    let (touched, touched_exts) = parse_porcelain_v1_z_touched_paths(&porcelain, false);
    assert_eq!(
        touched,
        vec!["crates/web/app.tsx", "new/dest.kt", "extra/new.mts"]
    );
    assert_eq!(
        touched_exts,
        [
            String::from(".kt"),
            String::from(".mts"),
            String::from(".tsx")
        ]
        .into_iter()
        .collect()
    );

    let extracted = extract_extensions_from_paths(&[
        "crates/core/src/Lib.RS",
        "crates/web/style.css",
        "windows\\dir\\App.TSX",
        ".gitignore",
        "Makefile",
        "trailing.",
        "archive/data.tar.gz",
    ]);
    assert_eq!(
        extracted,
        [
            String::from(".css"),
            String::from(".gz"),
            String::from(".rs"),
            String::from(".tsx"),
        ]
        .into_iter()
        .collect()
    );
    let owned_paths = vec![String::from("src/main.rs")];
    assert_eq!(
        extract_extensions_from_paths(&owned_paths),
        [String::from(".rs")].into_iter().collect()
    );
}

#[test]
fn directory_scan_preserves_source_dirs_and_skips_vcs_metadata()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!("beamshift-skills-dirscan-{}", std::process::id()));
    if dir.exists() {
        fs::remove_dir_all(&dir)?;
    }
    fs::create_dir_all(dir.join(".git"))?;
    fs::create_dir_all(dir.join("build"))?;
    fs::create_dir_all(dir.join("src"))?;
    fs::write(dir.join(".git/hook.py"), "print('ignore')")?;
    fs::write(dir.join("build/rules.nix"), "{}")?;
    fs::write(dir.join("src/main.rs"), "fn main() {}")?;

    let (paths, exts) = scan_directory_paths(&dir)?;
    fs::remove_dir_all(&dir)?;

    assert!(paths.iter().any(|path| path == "build/rules.nix"));
    assert!(paths.iter().any(|path| path == "src/main.rs"));
    assert!(!paths.iter().any(|path| path.contains(".git")));
    assert_eq!(
        exts,
        [String::from(".nix"), String::from(".rs")]
            .into_iter()
            .collect()
    );

    assert!(scan_directory_paths(Path::new("/nonexistent/beamshift-skills-missing")).is_err());
    Ok(())
}

#[test]
fn builtin_registry_invariants_hold() {
    assert!(!BUILTIN_SKILLS.is_empty());
    assert!(!BUILTIN_MODEL_GUIDANCE.is_empty());
    for skill in BUILTIN_SKILLS {
        assert!(!skill.body.trim().is_empty());
        assert!(!skill.roles.is_empty());
        for role in SkillRole::ALL {
            let found = find_on_demand_skill_for_role(skill.id, *role);
            let expected = skill.delivery == SkillDelivery::OnDemand && skill.roles.contains(role);
            assert_eq!(found.is_some(), expected);
        }
    }
    for role in SkillRole::ALL {
        let on_demand = on_demand_skills_for_role(*role);
        assert!(
            on_demand.iter().all(
                |skill| skill.delivery == SkillDelivery::OnDemand && skill.roles.contains(role)
            )
        );
    }
    assert!(role_uses_language_skills(SkillRole::Coding));
    assert!(role_uses_context_triggers(SkillRole::Coding));
    assert!(role_uses_language_skills(SkillRole::QuickMechanical));
    assert!(role_uses_context_triggers(SkillRole::QuickMechanical));
    assert_eq!(
        SkillRole::parse("quick_mechanical"),
        Some(SkillRole::QuickMechanical)
    );
    assert!(SkillRole::SUBAGENT_ROLES.contains(&SkillRole::QuickMechanical));
}

#[test]
fn quick_mechanical_matches_implementer_skill_resolution() {
    let build_request = |role| {
        SkillResolutionRequest::for_role(role)
            .with_extensions([String::from(".rs")].into_iter().collect())
            .with_repo_paths(vec![String::from("crates/foo/src/tests.rs")])
            .with_touched_paths(vec![String::from("crates/store/src/lib.rs")])
    };
    let quick = resolve_skills(&build_request(SkillRole::QuickMechanical));
    let implementer = resolve_skills(&build_request(SkillRole::Implementer));
    let quick_ids: Vec<&str> = quick.active.iter().map(|skill| skill.id).collect();
    let implementer_ids: Vec<&str> = implementer.active.iter().map(|skill| skill.id).collect();
    assert_eq!(quick_ids, implementer_ids);
    assert!(
        quick
            .active
            .iter()
            .any(|skill| skill.tier == SkillTier::CodingCore)
    );
    assert!(
        quick
            .active
            .iter()
            .any(|skill| skill.tier == SkillTier::Language)
    );
    assert!(
        quick
            .active
            .iter()
            .any(|skill| skill.tier == SkillTier::Scoped)
    );
}
