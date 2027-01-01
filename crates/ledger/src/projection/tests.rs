// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::ledger::{BlockId, Role};
use beamshift_core::llm::ReasoningOrigin;

use super::{
    ContentPart, HistoryPartFilter, LlmProjection, NeutralMessage, ProjectionBlock, ReasoningPart,
    ReasoningPartError, ReasoningPartInput, TurnPart, fold_history, projection_order,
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

fn origin(provider: &str, model: &str) -> Result<ReasoningOrigin, Box<dyn std::error::Error>> {
    Ok(ReasoningOrigin::try_new(provider, model)?)
}

#[test]
fn reasoning_part_rejects_empty_seals_ids_and_vacuous_inputs()
-> Result<(), Box<dyn std::error::Error>> {
    let orig = origin("openrouter", "openai/o3")?;

    assert_eq!(
        ReasoningPart::try_new(ReasoningPartInput {
            origin: orig.clone(),
            id: None,
            text: None,
            summary: None,
            encrypted: None,
            signature: None,
            scheme: None,
            output_position: None,
        }),
        Err(ReasoningPartError::Vacuous)
    );
    assert_eq!(
        ReasoningPart::try_new(ReasoningPartInput {
            origin: orig.clone(),
            id: Some(String::new()),
            text: Some(String::from("thought")),
            summary: None,
            encrypted: None,
            signature: None,
            scheme: None,
            output_position: None,
        }),
        Err(ReasoningPartError::EmptyId)
    );
    assert_eq!(
        ReasoningPart::try_new(ReasoningPartInput {
            origin: orig.clone(),
            id: None,
            text: None,
            summary: None,
            encrypted: Some(String::from("   ")),
            signature: None,
            scheme: None,
            output_position: None,
        }),
        Err(ReasoningPartError::EmptyEncrypted)
    );
    assert_eq!(
        ReasoningPart::try_new(ReasoningPartInput {
            origin: orig.clone(),
            id: None,
            text: None,
            summary: None,
            encrypted: None,
            signature: Some(String::new()),
            scheme: None,
            output_position: None,
        }),
        Err(ReasoningPartError::EmptySignature)
    );
    assert_eq!(
        ReasoningPart::try_new(ReasoningPartInput {
            origin: orig.clone(),
            id: None,
            text: Some(String::from("valid")),
            summary: None,
            encrypted: None,
            signature: None,
            scheme: Some(String::new()),
            output_position: None,
        }),
        Err(ReasoningPartError::EmptyScheme)
    );

    let valid = ReasoningPart::try_new(ReasoningPartInput {
        origin: orig,
        id: Some(String::from("rs_1")),
        text: Some(String::from("step 1")),
        summary: Some(String::from("summary")),
        encrypted: Some(String::from("opaque_blob")),
        signature: Some(String::from("sig_abc")),
        scheme: Some(String::from("responses_v1")),
        output_position: Some(0),
    })?;
    assert_eq!(valid.id(), Some("rs_1"));
    assert_eq!(valid.output_position(), Some(0));
    Ok(())
}

#[test]
fn prefix_seals_only_on_first_message_or_turn_and_degrades_late_system_contributions()
-> Result<(), Box<dyn std::error::Error>> {
    let orig = origin("openai", "gpt-5")?;
    let blocks = vec![
        SyntheticBlock::new(
            1,
            Some(LlmProjection::SystemPrefixContribution {
                content: String::from("base system"),
                announced_state: None,
            }),
        ),
        SyntheticBlock::new(2, None),
        SyntheticBlock::new(
            3,
            Some(LlmProjection::HistoryPartFilter(
                HistoryPartFilter::StripReasoningOrigin(orig),
            )),
        ),
        SyntheticBlock::new(
            4,
            Some(LlmProjection::SystemPrefixContribution {
                content: String::from("session skill"),
                announced_state: Some(String::from("skills")),
            }),
        ),
        SyntheticBlock::new(
            5,
            Some(LlmProjection::NeutralMessage {
                role: Role::User,
                parts: vec![ContentPart::Text(String::from("hello"))],
                announced_state: None,
            }),
        ),
        SyntheticBlock::new(
            6,
            Some(LlmProjection::SystemPrefixContribution {
                content: String::from("late addendum"),
                announced_state: None,
            }),
        ),
    ];

    let folded = fold_history(&blocks, |block| block.projection.clone());
    assert_eq!(folded.system_prefix, vec!["base system", "session skill"]);
    assert_eq!(
        folded.messages,
        vec![
            NeutralMessage {
                role: Role::User,
                parts: vec![ContentPart::Text(String::from("hello"))],
            },
            NeutralMessage {
                role: Role::System,
                parts: vec![ContentPart::Text(String::from("late addendum"))],
            },
        ]
    );
    Ok(())
}

#[test]
fn turn_contributions_reassemble_by_response_id_in_output_position_order()
-> Result<(), Box<dyn std::error::Error>> {
    let orig = origin("openrouter", "anthropic/claude")?;
    let reasoning = ReasoningPart::try_new(ReasoningPartInput {
        origin: orig,
        id: Some(String::from("r1")),
        text: Some(String::from("thinking")),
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
                    output_position: Some(2),
                    part: ContentPart::ToolUse {
                        call_id: String::from("call_1"),
                        name: String::from("read_file"),
                        input: String::from("{}"),
                    },
                }],
            }),
        ),
        SyntheticBlock::new(2, None),
        SyntheticBlock::new(
            3,
            Some(LlmProjection::TurnContribution {
                response_id: String::from("resp_1"),
                parts: vec![TurnPart {
                    output_position: Some(1),
                    part: ContentPart::Text(String::from("checking")),
                }],
            }),
        ),
        SyntheticBlock::new(
            4,
            Some(LlmProjection::TurnContribution {
                response_id: String::from("resp_1"),
                parts: vec![TurnPart {
                    output_position: None,
                    part: ContentPart::ReasoningPart(reasoning.clone()),
                }],
            }),
        ),
    ];

    let folded = fold_history(&blocks, |block| block.projection.clone());
    assert_eq!(folded.messages.len(), 1);
    assert_eq!(folded.messages[0].role, Role::Assistant);
    assert_eq!(
        folded.messages[0].parts,
        vec![
            ContentPart::ReasoningPart(reasoning),
            ContentPart::Text(String::from("checking")),
            ContentPart::ToolUse {
                call_id: String::from("call_1"),
                name: String::from("read_file"),
                input: String::from("{}"),
            },
        ]
    );
    Ok(())
}

#[test]
fn history_part_filter_strips_only_matching_reasoning_origin_non_destructively()
-> Result<(), Box<dyn std::error::Error>> {
    let origin_a = origin("provider_a", "model_a")?;
    let origin_b = origin("provider_b", "model_b")?;
    let part_a = ReasoningPart::try_new(ReasoningPartInput {
        origin: origin_a.clone(),
        id: None,
        text: Some(String::from("thought A")),
        summary: None,
        encrypted: None,
        signature: None,
        scheme: None,
        output_position: Some(0),
    })?;
    let part_b = ReasoningPart::try_new(ReasoningPartInput {
        origin: origin_b,
        id: None,
        text: Some(String::from("thought B")),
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
                response_id: String::from("resp_a"),
                parts: vec![
                    TurnPart {
                        output_position: Some(0),
                        part: ContentPart::ReasoningPart(part_a),
                    },
                    TurnPart {
                        output_position: Some(1),
                        part: ContentPart::Text(String::from("answer A")),
                    },
                ],
            }),
        ),
        SyntheticBlock::new(
            2,
            Some(LlmProjection::TurnContribution {
                response_id: String::from("resp_b"),
                parts: vec![
                    TurnPart {
                        output_position: Some(0),
                        part: ContentPart::ReasoningPart(part_b.clone()),
                    },
                    TurnPart {
                        output_position: Some(1),
                        part: ContentPart::Text(String::from("answer B")),
                    },
                ],
            }),
        ),
        SyntheticBlock::new(
            3,
            Some(LlmProjection::HistoryPartFilter(
                HistoryPartFilter::StripReasoningOrigin(origin_a),
            )),
        ),
    ];

    let folded = fold_history(&blocks, |block| block.projection.clone());
    assert_eq!(folded.messages.len(), 2);
    assert_eq!(
        folded.messages[0].parts,
        vec![ContentPart::Text(String::from("answer A"))]
    );
    assert_eq!(
        folded.messages[1].parts,
        vec![
            ContentPart::ReasoningPart(part_b),
            ContentPart::Text(String::from("answer B")),
        ]
    );
    Ok(())
}

#[test]
fn history_compaction_retains_only_latest_non_superseded_announcements() {
    let blocks = vec![
        SyntheticBlock::new(
            1,
            Some(LlmProjection::SystemPrefixContribution {
                content: String::from("sys prompt"),
                announced_state: None,
            }),
        ),
        SyntheticBlock::new(
            2,
            Some(LlmProjection::NeutralMessage {
                role: Role::User,
                parts: vec![ContentPart::Text(String::from("turn 1"))],
                announced_state: None,
            }),
        ),
        SyntheticBlock::new(
            3,
            Some(LlmProjection::SystemPrefixContribution {
                content: String::from("cwd=/old"),
                announced_state: Some(String::from("cwd")),
            }),
        ),
        SyntheticBlock::new(
            4,
            Some(LlmProjection::SystemPrefixContribution {
                content: String::from("cwd=/retained"),
                announced_state: Some(String::from("cwd")),
            }),
        ),
        SyntheticBlock::new(
            5,
            Some(LlmProjection::SystemPrefixContribution {
                content: String::from("branch=old"),
                announced_state: Some(String::from("branch")),
            }),
        ),
        SyntheticBlock::new(
            6,
            Some(LlmProjection::TurnContribution {
                response_id: String::from("resp_old"),
                parts: vec![TurnPart {
                    output_position: Some(0),
                    part: ContentPart::Text(String::from("old answer")),
                }],
            }),
        ),
        SyntheticBlock::new(
            7,
            Some(LlmProjection::HistoryCompaction {
                cut: BlockId::new(6),
                summary: String::from("Compacted summary"),
            }),
        ),
        SyntheticBlock::new(
            8,
            Some(LlmProjection::SystemPrefixContribution {
                content: String::from("branch=new"),
                announced_state: Some(String::from("branch")),
            }),
        ),
        SyntheticBlock::new(
            9,
            Some(LlmProjection::NeutralMessage {
                role: Role::User,
                parts: vec![ContentPart::Text(String::from("next turn"))],
                announced_state: None,
            }),
        ),
    ];

    let folded = fold_history(&blocks, |block| block.projection.clone());
    assert_eq!(folded.system_prefix, vec!["sys prompt"]);
    assert_eq!(folded.active_compaction_cut, Some(BlockId::new(6)));
    assert_eq!(
        folded.messages,
        vec![
            NeutralMessage {
                role: Role::System,
                parts: vec![ContentPart::Text(String::from("cwd=/retained"))],
            },
            NeutralMessage {
                role: Role::System,
                parts: vec![ContentPart::Text(String::from("Compacted summary"))],
            },
            NeutralMessage {
                role: Role::System,
                parts: vec![ContentPart::Text(String::from("branch=new"))],
            },
            NeutralMessage {
                role: Role::User,
                parts: vec![ContentPart::Text(String::from("next turn"))],
            },
        ]
    );
}

#[test]
fn projection_order_stably_honors_custom_projection_positions() {
    let blocks = vec![
        SyntheticBlock::new(1, None),
        SyntheticBlock::new(2, None),
        SyntheticBlock::new(3, None),
        SyntheticBlock::new(10, None).with_position(2),
        SyntheticBlock::new(11, None).with_position(2),
    ];

    let ordered_ids: Vec<i64> = projection_order(&blocks)
        .into_iter()
        .map(|block| block.block_id().as_i64())
        .collect();
    assert_eq!(ordered_ids, vec![1, 2, 10, 11, 3]);
}
