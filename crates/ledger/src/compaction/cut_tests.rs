// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::ledger::{BlockId, Role};
use beamshift_core::llm::ReasoningOrigin;

use crate::projection::{
    ContentPart, HistoryPartFilter, LlmProjection, NeutralMessage, ProjectionBlock, ReasoningPart,
    ReasoningPartInput, TurnPart, fold_history, fold_history_through,
};

use super::{
    CompactionCutLimits, CompactionCutOutcome, NoCutReason, compaction_cut, governing_cut,
};

struct TestBlock {
    id: BlockId,
    position: Option<i64>,
    projection: Option<LlmProjection>,
}

impl TestBlock {
    fn new(id: i64, projection: Option<LlmProjection>) -> Self {
        Self {
            id: BlockId::new(id),
            position: None,
            projection,
        }
    }
}

impl ProjectionBlock for TestBlock {
    fn block_id(&self) -> BlockId {
        self.id
    }

    fn projection_position(&self) -> Option<i64> {
        self.position
    }
}

fn user_block(id: i64, text: &str) -> TestBlock {
    TestBlock::new(
        id,
        Some(LlmProjection::NeutralMessage {
            role: Role::User,
            parts: vec![ContentPart::Text(text.to_owned())],
            announced_state: None,
        }),
    )
}

fn assistant_turn(id: i64, response_id: &str, parts: Vec<ContentPart>) -> TestBlock {
    TestBlock::new(
        id,
        Some(LlmProjection::TurnContribution {
            response_id: response_id.to_owned(),
            parts: parts
                .into_iter()
                .enumerate()
                .map(|(i, part)| TurnPart {
                    output_position: u32::try_from(i).ok(),
                    part,
                })
                .collect(),
        }),
    )
}

fn tool_result_block(id: i64, call_id: &str, content: &str) -> TestBlock {
    TestBlock::new(
        id,
        Some(LlmProjection::NeutralMessage {
            role: Role::Tool,
            parts: vec![ContentPart::ToolResult {
                call_id: call_id.to_owned(),
                content: content.to_owned(),
                is_error: false,
            }],
            announced_state: None,
        }),
    )
}

#[test]
fn compaction_cut_never_splits_tool_pairs_and_cuts_inside_multi_round_tool_loop() {
    let blocks = vec![
        TestBlock::new(
            1,
            Some(LlmProjection::SystemPrefixContribution {
                content: String::from("system prompt"),
                announced_state: None,
            }),
        ),
        user_block(2, &"u".repeat(1_000)),
        assistant_turn(
            3,
            "r1",
            vec![
                ContentPart::ToolUse {
                    call_id: String::from("c1"),
                    name: String::from("read"),
                    input: "a".repeat(200),
                },
                ContentPart::ToolUse {
                    call_id: String::from("c2"),
                    name: String::from("read"),
                    input: "b".repeat(200),
                },
            ],
        ),
        tool_result_block(4, "c1", &"x".repeat(2_000)),
        tool_result_block(5, "c2", &"y".repeat(2_000)),
        assistant_turn(
            6,
            "r2",
            vec![ContentPart::ToolUse {
                call_id: String::from("c3"),
                name: String::from("write"),
                input: "c".repeat(200),
            }],
        ),
        tool_result_block(7, "c3", &"z".repeat(2_000)),
        assistant_turn(8, "r3", vec![ContentPart::Text("final".repeat(400))]),
    ];

    let outcome = compaction_cut(
        &blocks,
        |b| b.projection.clone(),
        CompactionCutLimits::default(),
    );
    assert_eq!(
        outcome,
        CompactionCutOutcome::Cut {
            cut_block_id: BlockId::new(5),
            leaving_chars: 1_000 + (2 + 4 + 200) + (2 + 4 + 200) + (2 + 2_000) + (2 + 2_000),
            remaining_chars: (2 + 5 + 200) + (2 + 2_000) + 2_000,
        }
    );

    let tight_cover = compaction_cut(
        &blocks,
        |b| b.projection.clone(),
        CompactionCutLimits {
            covered_limit: Some(3_000),
            remaining_limit: None,
        },
    );
    assert_eq!(
        tight_cover,
        CompactionCutOutcome::Cut {
            cut_block_id: BlockId::new(2),
            leaving_chars: 1_000,
            remaining_chars: 8_625,
        }
    );
}

#[test]
fn compaction_cut_protects_entire_newest_assistant_turn_and_trailing_blocks() {
    let blocks = vec![
        user_block(1, &"u".repeat(100)),
        assistant_turn(2, "r1", vec![ContentPart::Text("old".repeat(100))]),
        assistant_turn(3, "r2", vec![ContentPart::Text("part-a".repeat(200))]),
        assistant_turn(
            4,
            "r2",
            vec![ContentPart::ToolUse {
                call_id: String::from("c9"),
                name: String::from("run"),
                input: "{}".to_owned(),
            }],
        ),
        tool_result_block(5, "c9", &"ok".repeat(500)),
        user_block(6, &"follow".repeat(500)),
    ];

    let outcome = compaction_cut(
        &blocks,
        |b| b.projection.clone(),
        CompactionCutLimits::default(),
    );
    assert!(matches!(
        outcome,
        CompactionCutOutcome::Cut { cut_block_id, .. } if cut_block_id.as_i64() <= 2
    ));
}

#[test]
fn compaction_cut_enforces_monotonicity_past_governing_cut() {
    let blocks = vec![
        user_block(1, &"a".repeat(500)),
        assistant_turn(2, "r1", vec![ContentPart::Text("b".repeat(500))]),
        TestBlock::new(
            3,
            Some(LlmProjection::HistoryCompaction {
                cut: BlockId::new(2),
                summary: String::from("prior summary"),
            }),
        ),
        assistant_turn(4, "r2", vec![ContentPart::Text("latest".repeat(100))]),
    ];

    assert_eq!(
        governing_cut(&blocks, |b| b.projection.clone()),
        Some(BlockId::new(2))
    );
    assert_eq!(
        compaction_cut(
            &blocks,
            |b| b.projection.clone(),
            CompactionCutLimits::default(),
        ),
        CompactionCutOutcome::NoCut {
            reason: NoCutReason::NoSafeBoundary,
        }
    );

    let mut extended = blocks;
    extended.push(user_block(5, &"c".repeat(400)));
    extended.push(assistant_turn(
        6,
        "r3",
        vec![ContentPart::Text("d".repeat(400))],
    ));

    let next = compaction_cut(
        &extended,
        |b| b.projection.clone(),
        CompactionCutLimits::default(),
    );
    let expected_min = u64::try_from("prior summary".chars().count()).unwrap_or(u64::MAX);
    assert!(matches!(
        next,
        CompactionCutOutcome::Cut {
            cut_block_id,
            leaving_chars,
            ..
        } if cut_block_id.as_i64() > 2 && leaving_chars >= expected_min
    ));
}

#[test]
fn compaction_cut_excludes_non_superseded_announced_state_from_leaving_weight() {
    let blocks = vec![
        TestBlock::new(
            1,
            Some(LlmProjection::NeutralMessage {
                role: Role::System,
                parts: vec![ContentPart::Text("env-v1".repeat(500))],
                announced_state: Some(String::from("env")),
            }),
        ),
        TestBlock::new(
            2,
            Some(LlmProjection::NeutralMessage {
                role: Role::System,
                parts: vec![ContentPart::Text("old-skill".repeat(100))],
                announced_state: Some(String::from("skill")),
            }),
        ),
        user_block(3, &"u".repeat(200)),
        assistant_turn(4, "r1", vec![ContentPart::Text("a".repeat(200))]),
        TestBlock::new(
            5,
            Some(LlmProjection::NeutralMessage {
                role: Role::System,
                parts: vec![ContentPart::Text("new-skill".repeat(50))],
                announced_state: Some(String::from("skill")),
            }),
        ),
        assistant_turn(6, "r2", vec![ContentPart::Text("final".repeat(200))]),
    ];

    let outcome = compaction_cut(
        &blocks,
        |b| b.projection.clone(),
        CompactionCutLimits {
            covered_limit: Some(1_400),
            remaining_limit: None,
        },
    );
    assert_eq!(
        outcome,
        CompactionCutOutcome::Cut {
            cut_block_id: BlockId::new(4),
            leaving_chars: 900 + 200 + 200,
            remaining_chars: 3_000 + 450 + 1_000,
        }
    );
}

#[test]
fn compaction_cut_honors_dual_window_limits_and_fold_history_through_matches_prefix()
-> Result<(), Box<dyn std::error::Error>> {
    let origin = ReasoningOrigin::try_new("prov", "m1")?;
    let stripped_part = ReasoningPart::try_new(ReasoningPartInput {
        origin: origin.clone(),
        id: None,
        text: Some("secret".repeat(1_000)),
        summary: None,
        encrypted: None,
        signature: None,
        scheme: None,
        output_position: Some(0),
    })?;
    let blocks = vec![
        TestBlock::new(
            1,
            Some(LlmProjection::SystemPrefixContribution {
                content: String::from("sys"),
                announced_state: None,
            }),
        ),
        user_block(2, &"u".repeat(1_000)),
        assistant_turn(
            3,
            "r1",
            vec![
                ContentPart::ReasoningPart(stripped_part),
                ContentPart::Text("a".repeat(1_000)),
            ],
        ),
        user_block(4, &"v".repeat(1_000)),
        assistant_turn(5, "r2", vec![ContentPart::Text("b".repeat(1_000))]),
        TestBlock::new(
            6,
            Some(LlmProjection::HistoryPartFilter(
                HistoryPartFilter::StripReasoningOrigin(origin),
            )),
        ),
    ];

    assert_eq!(
        compaction_cut(
            &blocks,
            |b| b.projection.clone(),
            CompactionCutLimits {
                covered_limit: Some(500),
                remaining_limit: None,
            },
        ),
        CompactionCutOutcome::NoCut {
            reason: NoCutReason::ExceedsCoveredLimit,
        }
    );
    assert_eq!(
        compaction_cut(
            &blocks,
            |b| b.projection.clone(),
            CompactionCutLimits {
                covered_limit: Some(5_000),
                remaining_limit: Some(500),
            },
        ),
        CompactionCutOutcome::NoCut {
            reason: NoCutReason::ExceedsRemainingLimit,
        }
    );

    let cut = compaction_cut(
        &blocks,
        |b| b.projection.clone(),
        CompactionCutLimits {
            covered_limit: Some(2_500),
            remaining_limit: Some(2_500),
        },
    );
    assert_eq!(
        cut,
        CompactionCutOutcome::Cut {
            cut_block_id: BlockId::new(3),
            leaving_chars: 2_000,
            remaining_chars: 2_000,
        }
    );

    let full = fold_history(&blocks, |b| b.projection.clone());
    let prefix = fold_history_through(&blocks, BlockId::new(3), |b| b.projection.clone());
    assert_eq!(prefix.system_prefix, full.system_prefix);
    assert_eq!(prefix.messages, full.messages[..2]);
    assert_eq!(
        prefix.messages[1],
        NeutralMessage {
            role: Role::Assistant,
            parts: vec![ContentPart::Text("a".repeat(1_000))],
        }
    );
    Ok(())
}
