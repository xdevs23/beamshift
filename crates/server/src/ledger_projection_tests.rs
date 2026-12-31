// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;

use beamshift_core::ledger::{
    Block, BlockId, BlockPayload, CompactionCause, InjectedContextItem, InjectedItemKind,
    ReasoningEffort, Role, SkillInjectionPhase, StatusKind,
};

use super::{
    SealedSystemPrefix, announced_injection_keys, blocks_since_last_compaction,
    build_model_guidance_items, build_skill_injection_items, filter_unannounced_model_guidance,
    filter_unannounced_skills, latest_announced_item_content, project_skill_injection_block,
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

fn user_text(id: i64, content: &str) -> Block {
    block(
        id,
        BlockPayload::Text {
            role: Role::User,
            content: content.to_owned(),
            queued_from: None,
        },
    )
}

fn assistant_text(id: i64, content: &str) -> Block {
    block(
        id,
        BlockPayload::Text {
            role: Role::Assistant,
            content: content.to_owned(),
            queued_from: None,
        },
    )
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
        user_text(4, "start"),
        sys(5, "Late prompt ignored"),
    ];
    let prefix = SealedSystemPrefix::from_ledger(&blocks);
    assert_eq!(
        prefix.as_ref().map(SealedSystemPrefix::as_str),
        Some("Role: Manager\n\nWorkspace: /project")
    );

    let no_leading = vec![user_text(1, "hi"), sys(2, "Late prompt")];
    assert_eq!(SealedSystemPrefix::from_ledger(&no_leading), None);
    assert_eq!(SealedSystemPrefix::from_ledger(&[]), None);

    let legacy = SealedSystemPrefix::legacy_static_base(String::from("Static base role"));
    assert_eq!(legacy.as_str(), "Static base role");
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
    assert_eq!(blocks_since_last_compaction(&blocks).len(), 2);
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
    assert!(blocks_since_last_compaction(&blocks).is_empty());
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
    assert_eq!(blocks_since_last_compaction(&blocks).len(), 1);
    assert_eq!(
        announced_injection_keys(&blocks),
        BTreeSet::from([(InjectedItemKind::Skill, String::from("writing-rust"))])
    );
}

#[test]
fn unaccepted_failed_dispatch_discards_pending_on_new_trigger() {
    let env_v1 = item(
        "workspace-environment",
        "Workspace Environment",
        InjectedItemKind::Environment,
        "dir=/wt-a",
    );
    let rust = item("writing-rust", "Writing Rust", InjectedItemKind::Skill, "r");

    let failed_then_new_user = vec![
        user_text(1, "first attempt"),
        inj(
            2,
            SkillInjectionPhase::SessionStart,
            vec![env_v1, rust.clone()],
        ),
        block(
            3,
            BlockPayload::Status {
                kind: StatusKind::ScratchFolderRecreated { detail: None },
            },
        ),
        block(
            4,
            BlockPayload::TurnError {
                message: String::from("dispatch failed"),
            },
        ),
        user_text(5, "second attempt"),
    ];
    assert!(announced_injection_keys(&failed_then_new_user).is_empty());
    assert_eq!(
        latest_announced_item_content(
            &failed_then_new_user,
            InjectedItemKind::Environment,
            "workspace-environment"
        ),
        None
    );

    let interrupted_then_wake = vec![
        user_text(1, "first attempt"),
        inj(2, SkillInjectionPhase::SessionStart, vec![rust]),
        block(
            3,
            BlockPayload::Status {
                kind: StatusKind::Interrupted { detail: None },
            },
        ),
        block(
            4,
            BlockPayload::ScheduledWake {
                schedule_id: None,
                label: None,
                prompt: String::from("check"),
                fired_at: 1,
            },
        ),
    ];
    assert!(announced_injection_keys(&interrupted_then_wake).is_empty());
}

#[test]
fn failed_dispatch_preserves_pending_across_retry_and_commits_prior_progress() {
    let env_v1 = item(
        "workspace-environment",
        "Workspace Environment",
        InjectedItemKind::Skill,
        "dir=/wt-a",
    );
    let env_v2 = item(
        "workspace-environment",
        "Workspace Environment",
        InjectedItemKind::Skill,
        "dir=/wt-b",
    );
    let rust = item("writing-rust", "Writing Rust", InjectedItemKind::Skill, "r");

    let failed_then_retry = vec![
        user_text(1, "first attempt"),
        inj(
            2,
            SkillInjectionPhase::SessionStart,
            vec![env_v1.clone(), rust],
        ),
        block(
            3,
            BlockPayload::TurnError {
                message: String::from("dispatch failed"),
            },
        ),
        block(
            4,
            BlockPayload::TurnRetry {
                for_error_block_id: BlockId::new(3),
            },
        ),
    ];
    assert_eq!(
        announced_injection_keys(&failed_then_retry),
        BTreeSet::from([
            (
                InjectedItemKind::Skill,
                String::from("workspace-environment")
            ),
            (InjectedItemKind::Skill, String::from("writing-rust")),
        ])
    );
    assert_eq!(
        latest_announced_item_content(
            &failed_then_retry,
            InjectedItemKind::Skill,
            "workspace-environment"
        ),
        Some("dir=/wt-a")
    );

    let progress_then_fail_then_new_user = vec![
        user_text(1, "first attempt"),
        inj(2, SkillInjectionPhase::SessionStart, vec![env_v1]),
        assistant_text(3, "partial output"),
        block(
            4,
            BlockPayload::TurnError {
                message: String::from("stream cut"),
            },
        ),
        user_text(5, "switch worktree"),
        inj(6, SkillInjectionPhase::TurnAddendum, vec![env_v2]),
        block(
            7,
            BlockPayload::TurnError {
                message: String::from("dispatch rejected"),
            },
        ),
        user_text(8, "try again"),
    ];
    assert_eq!(
        latest_announced_item_content(
            &progress_then_fail_then_new_user,
            InjectedItemKind::Skill,
            "workspace-environment"
        ),
        Some("dir=/wt-a")
    );
}

#[test]
fn project_skill_injection_block_renders_stored_verbatim_content_for_retired_ids() {
    assert_eq!(
        project_skill_injection_block(SkillInjectionPhase::SessionStart, &[]),
        None
    );
    let session_items = vec![item(
        "writing-rust",
        "Writing Rust",
        InjectedItemKind::Skill,
        "EXACT RUST",
    )];
    let session_rendered =
        project_skill_injection_block(SkillInjectionPhase::SessionStart, &session_items);
    assert_eq!(
        session_rendered.as_deref(),
        Some("# Beamshift Engineering Guidance\n\n## Writing Rust (writing-rust)\n\nEXACT RUST")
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
    let text = rendered.as_deref().unwrap_or("");
    assert!(text.starts_with("# Subagent Context & Guidance\n"));
    assert!(text.contains("## Retired Skill (retired-skill-1999)\n\nEXACT SKILL\n"));
    assert!(text.contains("## synthetic-model-99\n\nEXACT MG\n"));
    assert!(text.contains("## Review Protocol (review-protocol-v0)\n\nEXACT PROTO\n"));
    assert!(text.contains("## Review Lens: Retired Lens (retired-lens-7)\n\nEXACT LENS"));
}

#[test]
fn builders_and_filters_capture_and_deduplicate_skill_and_model_guidance_entries() {
    let skill_a = beamshift_skills::SkillEntry {
        id: "synthetic-skill-a",
        title: "Synthetic Skill A",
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
        body: "Synthetic skill A body.",
    };
    let skill_b = beamshift_skills::SkillEntry {
        id: "synthetic-skill-b",
        title: "Synthetic Skill B",
        ..skill_a
    };
    let announced = BTreeSet::from([
        (InjectedItemKind::Skill, String::from("synthetic-skill-a")),
        (
            InjectedItemKind::ModelGuidance,
            String::from("synthetic-guidance-a"),
        ),
    ]);
    let remaining_skills = filter_unannounced_skills([&skill_a, &skill_b], &announced);
    assert_eq!(remaining_skills.len(), 1);
    assert_eq!(remaining_skills[0].id, "synthetic-skill-b");

    assert_eq!(
        build_skill_injection_items(&[&skill_a]),
        vec![item(
            "synthetic-skill-a",
            "Synthetic Skill A",
            InjectedItemKind::Skill,
            "Synthetic skill A body.",
        )]
    );

    let guidance_a = beamshift_skills::ModelGuidanceEntry {
        id: "synthetic-guidance-a",
        models: &["synthetic-model-a"],
        body: "Synthetic guidance A body.",
    };
    let guidance_b = beamshift_skills::ModelGuidanceEntry {
        id: "synthetic-guidance-b",
        models: &["synthetic-model-b"],
        body: "Synthetic guidance B body.",
    };
    let remaining_guidance =
        filter_unannounced_model_guidance([&guidance_a, &guidance_b], &announced);
    assert_eq!(remaining_guidance.len(), 1);
    assert_eq!(remaining_guidance[0].id, "synthetic-guidance-b");

    assert_eq!(
        build_model_guidance_items(&[&guidance_a]),
        vec![item(
            "synthetic-guidance-a",
            "synthetic-guidance-a",
            InjectedItemKind::ModelGuidance,
            "Synthetic guidance A body.",
        )]
    );
}

#[test]
fn system_notice_is_excluded_from_sealed_prefix_and_does_not_count_as_model_progress() {
    use beamshift_core::ledger::SystemNoticeCategory;

    let skill = item(
        "writing-rust",
        "Writing Rust",
        InjectedItemKind::Skill,
        "Body",
    );
    let blocks = vec![
        block(
            1,
            BlockPayload::SystemPrompt {
                content: String::from("Base prefix"),
            },
        ),
        block(
            2,
            BlockPayload::SystemNotice {
                category: SystemNoticeCategory::VmMemory,
                source: String::from("PreInvocation hook"),
                content: String::from("Host memory is 91% used."),
            },
        ),
        inj(3, SkillInjectionPhase::SessionStart, vec![skill]),
        block(
            4,
            BlockPayload::TurnError {
                message: String::from("transient provider error"),
            },
        ),
        block(
            5,
            BlockPayload::SystemNotice {
                category: SystemNoticeCategory::VmCpu,
                source: String::from("PreInvocation hook"),
                content: String::from("14.0 cores busy."),
            },
        ),
    ];

    let prefix = SealedSystemPrefix::from_ledger(&blocks);
    assert_eq!(
        prefix.as_ref().map(SealedSystemPrefix::as_str),
        Some("Base prefix")
    );
    assert!(announced_injection_keys(&blocks).is_empty());
}
