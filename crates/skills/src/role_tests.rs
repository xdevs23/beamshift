// SPDX-License-Identifier: AGPL-3.0-only

use crate::{SkillAction, SkillResolutionRequest, SkillRole, SkillTier, resolve_skills};

#[test]
fn security_role_classification_and_action_inference_separate_review_and_implementation() {
    for (raw, expected) in [
        ("security", SkillRole::Security),
        ("security-r2", SkillRole::Security),
        ("security-hardening", SkillRole::Security),
        ("auth-security", SkillRole::Security),
        ("security-reviewer-r2", SkillRole::Reviewer),
        ("security-auditor", SkillRole::Reviewer),
        ("reviewer-security", SkillRole::Reviewer),
        ("code-review-security", SkillRole::Reviewer),
        ("code_review_security", SkillRole::Reviewer),
        ("code-review-security-r2", SkillRole::Reviewer),
        ("security-implementer", SkillRole::Implementer),
    ] {
        assert_eq!(SkillRole::from_subagent_role(raw), expected, "role={raw}");
    }

    for (raw, expects_security) in [
        ("security", true),
        ("security-r2", true),
        ("security-reviewer-r2", true),
        ("security-auditor", true),
        ("reviewer-security", true),
        ("code-review-security", true),
        ("code-review-security-r2", true),
        ("security-implementer", true),
        ("auth-security", true),
        ("impl-security-settings-ui", false),
        ("reviewer-architecture", false),
        ("implementer", false),
    ] {
        assert_eq!(
            SkillAction::inferred_from_subagent_role(raw)
                .contains(&SkillAction::SecurityAndPrivacy),
            expects_security,
            "role={raw}"
        );
    }
}

#[test]
fn security_skill_role_activates_security_and_coding_guidance_by_default() {
    assert_eq!(SkillRole::parse("security"), Some(SkillRole::Security));
    assert!(SkillRole::SUBAGENT_ROLES.contains(&SkillRole::Security));

    let resolved = resolve_skills(
        &SkillResolutionRequest::for_role(SkillRole::Security)
            .with_extensions([String::from(".rs")].into_iter().collect()),
    );
    assert!(
        resolved
            .active
            .iter()
            .any(|skill| skill.id == "security-and-privacy")
    );
    assert!(
        resolved
            .active
            .iter()
            .any(|skill| skill.tier == SkillTier::Universal)
    );
    assert!(
        resolved
            .active
            .iter()
            .any(|skill| skill.tier == SkillTier::CodingCore)
    );
    assert!(
        resolved
            .active
            .iter()
            .any(|skill| skill.tier == SkillTier::Language)
    );
}

#[test]
fn low_level_engineering_role_classification_separates_review_research_and_implementer() {
    for (raw, expected) in [
        ("low_level_engineering", SkillRole::LowLevelEngineering),
        ("low-level-engineering", SkillRole::LowLevelEngineering),
        ("low-level-engineering-r2", SkillRole::LowLevelEngineering),
        ("low-level-ffi", SkillRole::LowLevelEngineering),
        ("syscall-low-level", SkillRole::LowLevelEngineering),
        (
            "wire-format-low-level-engineering",
            SkillRole::LowLevelEngineering,
        ),
        (
            "wire-format-low-level-engineer",
            SkillRole::LowLevelEngineering,
        ),
        ("ffi-lowlevel-engineer", SkillRole::LowLevelEngineering),
        ("lowlevel-parser", SkillRole::LowLevelEngineering),
        ("low-level-reviewer", SkillRole::Reviewer),
        ("reviewer-low-level", SkillRole::Reviewer),
        ("code-review-low-level", SkillRole::Reviewer),
        ("low-level-implementer", SkillRole::Implementer),
        ("implementer-low-level", SkillRole::Implementer),
        ("low-level-research", SkillRole::Scratch),
        ("low-level-audit", SkillRole::Scratch),
        ("impl-413-low-level-eng-role", SkillRole::Scratch),
    ] {
        assert_eq!(SkillRole::from_subagent_role(raw), expected, "role={raw}");
    }
}

#[test]
fn low_level_engineering_includes_implementation_and_language_skills_and_excludes_architecture_and_ui()
 {
    assert_eq!(
        SkillRole::parse("low_level_engineering"),
        Some(SkillRole::LowLevelEngineering)
    );
    assert!(SkillRole::SUBAGENT_ROLES.contains(&SkillRole::LowLevelEngineering));
    assert!(crate::role_uses_language_skills(
        SkillRole::LowLevelEngineering
    ));
    assert!(crate::role_uses_context_triggers(
        SkillRole::LowLevelEngineering
    ));

    let all_extensions = [
        ".rs", ".c", ".go", ".py", ".kt", ".ts", ".nix", ".css", ".html",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let resolved = resolve_skills(
        &SkillResolutionRequest::for_role(SkillRole::LowLevelEngineering)
            .with_extensions(all_extensions)
            .with_repo_paths(vec![
                String::from("crates/store/src/lib.rs"),
                String::from("crates/foo/tests.rs"),
                String::from("Cargo.toml"),
                String::from("crates/web/style.css"),
            ])
            .with_touched_paths(vec![
                String::from("crates/store/src/migrations.rs"),
                String::from("crates/server/src/auth.rs"),
                String::from("crates/web/src/app.rs"),
                String::from("Cargo.toml"),
                String::from("locales/en.ftl"),
            ])
            .with_context_text(
                "Implement syscall wire parser, storage migration, auth token, tests, build, ui layout design draft and marketing copy",
            ),
    );
    let active_ids: Vec<&str> = resolved.active.iter().map(|skill| skill.id).collect();

    for expected in [
        "hygiene",
        "writing-code",
        "handling-errors",
        "verifying-work",
        "commits",
        "working-with-outside-systems",
        "changing-the-build",
        "storing-data",
        "writing-tests",
        "security-and-privacy",
        "writing-rust",
        "writing-c-cpp",
        "writing-go",
        "writing-python",
        "writing-kotlin",
        "writing-typescript",
        "writing-nix",
    ] {
        assert!(
            active_ids.contains(&expected),
            "expected low_level_engineering to include skill '{expected}', got: {active_ids:?}"
        );
    }

    for excluded in [
        "designing-architecture",
        "hollow-lattice",
        "building-screens",
        "ui-design",
        "ux-design",
        "web-design",
        "design-drafts",
        "copywriting",
        "visual-decisions",
    ] {
        assert!(
            !active_ids.contains(&excluded),
            "expected low_level_engineering to exclude skill '{excluded}', got: {active_ids:?}"
        );
    }
}
