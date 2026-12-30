// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;

use beamshift_core::ledger::{
    Block, BlockId, BlockPayload, CompactionCause, InjectedContextItem, InjectedItemKind,
    ReasoningEffort, Role, SkillInjectionPhase, StatusKind,
};

use super::{
    SealedSystemPrefix, announced_injection_keys, build_model_guidance_items,
    build_skill_injection_items, project_skill_injection_block,
};

fn block(id: i64, payload: BlockPayload) -> Block {
    Block {
        id: BlockId::new(id),
        created_at: id,
        frontend_visible: true,
        payload,
    }
}

fn sys(id: i64, content: &str) -> Block {
    block(
        id,
        BlockPayload::SystemPrompt {
            content: content.to_owned(),
        },
    )
}

fn inj(id: i64, phase: SkillInjectionPhase, items: Vec<InjectedContextItem>) -> Block {
    block(id, BlockPayload::SkillInjection { phase, items })
}

fn item(id: &str, title: &str, kind: InjectedItemKind, content: &str) -> InjectedContextItem {
    InjectedContextItem {
        id: id.to_owned(),
        title: title.to_owned(),
        kind,
        content: content.to_owned(),
    }
}

#[test]
fn sealed_system_prefix_concatenates_leading_blocks_and_seals_at_first_non_prefix_block() {
    let blocks = vec![
        block(
            1,
            BlockPayload::ConversationConfig {
                harness: String::from("pi"),
                model: String::from("pi-default"),
                reasoning_effort: ReasoningEffort::Medium,
            },
        ),
        sys(2, "Role: Manager"),
        sys(3, "Workspace: /project"),
        block(
            4,
            BlockPayload::Text {
                role: Role::User,
                content: String::from("start"),
                queued_from: None,
            },
        ),
        sys(5, "Late prompt ignored"),
    ];
    let prefix = SealedSystemPrefix::from_ledger(&blocks);
    assert_eq!(
        prefix.as_ref().map(SealedSystemPrefix::as_str),
        Some("Role: Manager\n\nWorkspace: /project")
    );
    assert_eq!(
        prefix.map(SealedSystemPrefix::into_string),
        Some(String::from("Role: Manager\n\nWorkspace: /project"))
    );

    let no_leading = vec![
        block(
            1,
            BlockPayload::Text {
                role: Role::User,
                content: String::from("hi"),
                queued_from: None,
            },
        ),
        sys(2, "Late prompt"),
    ];
    assert_eq!(SealedSystemPrefix::from_ledger(&no_leading), None);
    assert_eq!(SealedSystemPrefix::from_ledger(&[]), None);

    let legacy = SealedSystemPrefix::legacy_static_base(String::from("Static base role"));
    assert_eq!(legacy.as_str(), "Static base role");
    assert_eq!(legacy.into_string(), "Static base role");
}

#[test]
fn announced_injection_keys_deduplicates_and_resets_after_compaction() {
    let mut blocks = vec![
        inj(
            1,
            SkillInjectionPhase::SessionStart,
            vec![
                item(
                    "writing-rust",
                    "Writing Rust",
                    InjectedItemKind::Skill,
                    "old",
                ),
                item(
                    "gemini-neon",
                    "gemini-neon",
                    InjectedItemKind::ModelGuidance,
                    "g1",
                ),
            ],
        ),
        inj(
            2,
            SkillInjectionPhase::TurnAddendum,
            vec![
                item(
                    "writing-rust",
                    "Writing Rust",
                    InjectedItemKind::Skill,
                    "dup",
                ),
                item(
                    "verifying-work",
                    "Verifying Work",
                    InjectedItemKind::Skill,
                    "v1",
                ),
            ],
        ),
    ];
    assert_eq!(
        announced_injection_keys(&blocks),
        BTreeSet::from([
            (InjectedItemKind::Skill, String::from("writing-rust")),
            (InjectedItemKind::Skill, String::from("verifying-work")),
            (InjectedItemKind::ModelGuidance, String::from("gemini-neon")),
        ])
    );

    let compacted = StatusKind::Compacted {
        cause: CompactionCause::Automatic,
    };
    blocks.push(block(3, BlockPayload::Status { kind: compacted }));
    assert!(announced_injection_keys(&blocks).is_empty());

    blocks.push(inj(
        4,
        SkillInjectionPhase::TurnAddendum,
        vec![item(
            "writing-rust",
            "Writing Rust",
            InjectedItemKind::Skill,
            "new",
        )],
    ));
    assert_eq!(
        announced_injection_keys(&blocks),
        BTreeSet::from([(InjectedItemKind::Skill, String::from("writing-rust"))])
    );
}

#[test]
fn project_skill_injection_block_renders_stored_verbatim_content_for_retired_ids() {
    assert_eq!(
        project_skill_injection_block(SkillInjectionPhase::SessionStart, &[]),
        ""
    );
    let items = vec![
        item(
            "retired-skill-1999",
            "Retired Skill",
            InjectedItemKind::Skill,
            "EXACT SKILL",
        ),
        item(
            "synthetic-model-99",
            "synthetic-model-99",
            InjectedItemKind::ModelGuidance,
            "EXACT MG",
        ),
        item(
            "review-protocol-v0",
            "Review Protocol",
            InjectedItemKind::ReviewProtocol,
            "EXACT PROTO",
        ),
        item(
            "retired-lens-7",
            "Retired Lens",
            InjectedItemKind::ReviewLens,
            "EXACT LENS",
        ),
    ];
    let rendered = project_skill_injection_block(SkillInjectionPhase::SubagentStart, &items);
    assert!(rendered.starts_with("# Subagent Context & Guidance\n"));
    assert!(rendered.contains("## Retired Skill (retired-skill-1999)\n\nEXACT SKILL\n"));
    assert!(rendered.contains("## synthetic-model-99\n\nEXACT MG\n"));
    assert!(rendered.contains("## Review Protocol (review-protocol-v0)\n\nEXACT PROTO\n"));
    assert!(rendered.contains("## Review Lens: Retired Lens (retired-lens-7)\n\nEXACT LENS\n"));
}

#[test]
fn builders_capture_verbatim_skill_and_model_guidance_entries() {
    let skill = beamshift_skills::SkillEntry {
        id: "synthetic-skill",
        title: "Synthetic Skill",
        description: "desc",
        delivery: beamshift_skills::SkillDelivery::Auto,
        tier: beamshift_skills::SkillTier::Universal,
        roles: &[],
        default_for_roles: &[],
        actions: &[],
        extensions: &[],
        repo_path_patterns: &[],
        touched_path_patterns: &[],
        signal_terms: &[],
        body: "Synthetic skill body.",
    };
    assert_eq!(
        build_skill_injection_items(&[&skill]),
        vec![item(
            "synthetic-skill",
            "Synthetic Skill",
            InjectedItemKind::Skill,
            "Synthetic skill body.",
        )]
    );
    let guidance = beamshift_skills::ModelGuidanceEntry {
        id: "synthetic-guidance",
        models: &["synthetic-model"],
        body: "Synthetic guidance body.",
    };
    assert_eq!(
        build_model_guidance_items(&[&guidance]),
        vec![item(
            "synthetic-guidance",
            "synthetic-guidance",
            InjectedItemKind::ModelGuidance,
            "Synthetic guidance body.",
        )]
    );
}
