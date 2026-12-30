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
