// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::ledger::{BlockId, Role};
use beamshift_core::llm::ReasoningOrigin;

use super::{
    ContentPart, HistoryPartFilter, LlmProjection, NeutralMessage, ProjectionBlock, ReasoningPart,
    ReasoningPartInput, TurnPart, fold_history,
};

struct SyntheticBlock {
    id: BlockId,
    position: Option<i64>,
    projection: Option<LlmProjection>,
}

impl SyntheticBlock {
    fn new(id: i64, projection: Option<LlmProjection>) -> Self {
        Self {
            id: BlockId::new(id),
            position: None,
            projection,
        }
    }

    fn with_position(mut self, position: i64) -> Self {
        self.position = Some(position);
        self
    }
}

impl ProjectionBlock for SyntheticBlock {
    fn block_id(&self) -> BlockId {
        self.id
    }

    fn projection_position(&self) -> Option<i64> {
        self.position
    }
}

#[test]
fn compaction_drops_superseded_unsealed_prefix_announcement() {
    let blocks = vec![
        SyntheticBlock::new(
            1,
            Some(LlmProjection::SystemPrefixContribution {
                content: String::from("base system"),
                announced_state: None,
            }),
        ),
        SyntheticBlock::new(
            2,
            Some(LlmProjection::SystemPrefixContribution {
                content: String::from("cwd=/initial"),
                announced_state: Some(String::from("cwd")),
            }),
        ),
        SyntheticBlock::new(
            3,
            Some(LlmProjection::SystemPrefixContribution {
                content: String::from("mode=plan"),
                announced_state: Some(String::from("mode")),
            }),
        ),
        SyntheticBlock::new(
            4,
            Some(LlmProjection::NeutralMessage {
                role: Role::User,
                parts: vec![ContentPart::Text(String::from("old turn"))],
                announced_state: None,
            }),
        ),
        SyntheticBlock::new(
            5,
            Some(LlmProjection::HistoryCompaction {
                cut: BlockId::new(4),
                summary: String::from("Compacted"),
            }),
        ),
        SyntheticBlock::new(
            6,
            Some(LlmProjection::SystemPrefixContribution {
                content: String::from("cwd=/updated"),
                announced_state: Some(String::from("cwd")),
            }),
        ),
    ];

    let folded = fold_history(&blocks, |block| block.projection.clone());
    assert_eq!(folded.system_prefix, vec!["base system", "mode=plan"]);
    assert_eq!(
        folded.messages,
        vec![
            NeutralMessage {
                role: Role::System,
                parts: vec![ContentPart::Text(String::from("Compacted"))],
            },
            NeutralMessage {
                role: Role::System,
                parts: vec![ContentPart::Text(String::from("cwd=/updated"))],
            },
        ]
    );
}

#[test]
fn retroactive_reasoning_strip_preserves_turn_slot_order_and_drops_empty_turns()
-> Result<(), Box<dyn std::error::Error>> {
    let stripped_origin = ReasoningOrigin::try_new("provider_a", "model_a")?;
    let stripped_part = ReasoningPart::try_new(ReasoningPartInput {
        origin: stripped_origin.clone(),
        id: Some(String::from("r_1")),
        text: Some(String::from("secret thought")),
        summary: None,
        encrypted: None,
        signature: None,
        scheme: None,
        output_position: Some(0),
    })?;

    let blocks = vec![
        SyntheticBlock::new(
            1,
            Some(LlmProjection::TurnContribution {
                response_id: String::from("resp_1"),
                parts: vec![TurnPart {
                    output_position: Some(0),
                    part: ContentPart::ReasoningPart(stripped_part.clone()),
                }],
            }),
        ),
        SyntheticBlock::new(
            2,
            Some(LlmProjection::NeutralMessage {
                role: Role::System,
                parts: vec![ContentPart::Text(String::from("interleaved notice"))],
                announced_state: None,
            }),
        ),
        SyntheticBlock::new(
            3,
            Some(LlmProjection::TurnContribution {
                response_id: String::from("resp_1"),
                parts: vec![TurnPart {
                    output_position: Some(1),
                    part: ContentPart::Text(String::from("answer for resp_1")),
                }],
            }),
        ),
        SyntheticBlock::new(
            4,
            Some(LlmProjection::TurnContribution {
                response_id: String::from("resp_only_reasoning"),
                parts: vec![TurnPart {
                    output_position: Some(0),
                    part: ContentPart::ReasoningPart(stripped_part),
                }],
            }),
        ),
        SyntheticBlock::new(
            5,
            Some(LlmProjection::HistoryPartFilter(
                HistoryPartFilter::StripReasoningOrigin(stripped_origin),
            )),
        ),
    ];

    let folded = fold_history(&blocks, |block| block.projection.clone());
    assert_eq!(
        folded.messages,
        vec![
            NeutralMessage {
                role: Role::Assistant,
                parts: vec![ContentPart::Text(String::from("answer for resp_1"))],
            },
            NeutralMessage {
                role: Role::System,
                parts: vec![ContentPart::Text(String::from("interleaved notice"))],
            },
        ]
    );
    Ok(())
}

#[test]
fn compaction_cut_aligns_with_projection_positions() {
    let blocks = vec![
        SyntheticBlock::new(
            1,
            Some(LlmProjection::NeutralMessage {
                role: Role::User,
                parts: vec![ContentPart::Text(String::from("early msg"))],
                announced_state: None,
            }),
        ),
        SyntheticBlock::new(
            2,
            Some(LlmProjection::NeutralMessage {
                role: Role::User,
                parts: vec![ContentPart::Text(String::from("repositioned after cut"))],
                announced_state: None,
            }),
        )
        .with_position(8),
        SyntheticBlock::new(
            5,
            Some(LlmProjection::NeutralMessage {
                role: Role::Assistant,
                parts: vec![ContentPart::Text(String::from("cut boundary"))],
                announced_state: None,
            }),
        ),
        SyntheticBlock::new(
            6,
            Some(LlmProjection::HistoryCompaction {
                cut: BlockId::new(5),
                summary: String::from("Summary up to 5"),
            }),
        ),
        SyntheticBlock::new(
            10,
            Some(LlmProjection::NeutralMessage {
                role: Role::System,
                parts: vec![ContentPart::Text(String::from("late annotation pre-cut"))],
                announced_state: None,
            }),
        )
        .with_position(3),
        SyntheticBlock::new(
            11,
            Some(LlmProjection::NeutralMessage {
                role: Role::System,
                parts: vec![ContentPart::Text(String::from("retained pre-cut state"))],
                announced_state: Some(String::from("env")),
            }),
        )
        .with_position(4),
    ];

    let folded = fold_history(&blocks, |block| block.projection.clone());
    assert_eq!(folded.active_compaction_cut, Some(BlockId::new(5)));
    assert_eq!(
        folded.messages,
        vec![
            NeutralMessage {
                role: Role::System,
                parts: vec![ContentPart::Text(String::from("retained pre-cut state"))],
            },
            NeutralMessage {
                role: Role::System,
                parts: vec![ContentPart::Text(String::from("Summary up to 5"))],
            },
            NeutralMessage {
                role: Role::User,
                parts: vec![ContentPart::Text(String::from("repositioned after cut"))],
            },
        ]
    );
}
