// SPDX-License-Identifier: AGPL-3.0-only

use super::block::{
    BlockId, BlockKind, BlockPayload, BlockRef, CompactionCause, InjectedContextItem,
    InjectedItemKind, SkillInjectionPhase, StreamableBlockKind, SystemNoticeCategory, TitleSource,
};
use super::llm_blocks::{
    CompactionOutcome, ContextCompactionBlock, ModelCapabilityBlock, ReasoningRefusalBlock,
};
use crate::llm::{
    CapabilitySource, CapabilitySources, LearnedCapabilityLimits, ModelCapabilities,
    ReasoningOrigin, WireFormat,
};

#[test]
fn title_source_formats_closed_set() {
    for source in TitleSource::ALL {
        assert_eq!(source.to_string(), source.as_str());
    }
}

#[test]
fn system_prompt_and_skill_injection_are_non_streamable_non_trigger_and_ref_free() {
    assert_eq!(
        StreamableBlockKind::from_block_kind(BlockKind::SystemPrompt),
        None
    );
    assert_eq!(
        StreamableBlockKind::from_block_kind(BlockKind::SkillInjection),
        None
    );

    let sys: BlockPayload<BlockRef> = BlockPayload::SystemPrompt {
        content: String::from("base role prompt"),
    };
    assert_eq!(sys.kind(), BlockKind::SystemPrompt);
    assert!(!sys.is_turn_trigger());
    assert_eq!(sys.referenced_block_id(), None);
    let mapped_sys: Result<BlockPayload<BlockId>, ()> = sys.try_map_refs(|_| Err(()));
    assert_eq!(
        mapped_sys,
        Ok(BlockPayload::SystemPrompt {
            content: String::from("base role prompt"),
        })
    );

    let items = vec![InjectedContextItem {
        id: String::from("writing-rust"),
        title: String::from("Writing Rust"),
        kind: InjectedItemKind::Skill,
        content: String::from("Use idiomatic Rust."),
    }];
    let inj: BlockPayload<BlockRef> = BlockPayload::SkillInjection {
        phase: SkillInjectionPhase::SessionStart,
        items: items.clone(),
    };
    assert_eq!(inj.kind(), BlockKind::SkillInjection);
    assert!(!inj.is_turn_trigger());
    assert_eq!(inj.referenced_block_id(), None);
    let mapped_inj: Result<BlockPayload<BlockId>, ()> = inj.try_map_refs(|_| Err(()));
    assert_eq!(
        mapped_inj,
        Ok(BlockPayload::SkillInjection {
            phase: SkillInjectionPhase::SessionStart,
            items,
        })
    );

    for category in SystemNoticeCategory::ALL {
        assert_eq!(category.to_string(), category.as_str());
    }
    assert_eq!(
        StreamableBlockKind::from_block_kind(BlockKind::SystemNotice),
        None
    );
    let notice: BlockPayload<BlockRef> = BlockPayload::SystemNotice {
        category: SystemNoticeCategory::VmMemory,
        source: String::from("PreInvocation hook"),
        content: String::from("Host memory is 90% used."),
    };
    assert_eq!(notice.kind(), BlockKind::SystemNotice);
    assert!(!notice.is_turn_trigger());
    assert_eq!(notice.referenced_block_id(), None);
    let mapped_notice: Result<BlockPayload<BlockId>, ()> = notice.try_map_refs(|_| Err(()));
    assert_eq!(
        mapped_notice,
        Ok(BlockPayload::SystemNotice {
            category: SystemNoticeCategory::VmMemory,
            source: String::from("PreInvocation hook"),
            content: String::from("Host memory is 90% used."),
        })
    );
}

#[test]
fn llm_ledger_blocks_are_non_streamable_non_trigger_and_map_compaction_cut_ref()
-> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(
        StreamableBlockKind::from_block_kind(BlockKind::ModelCapability),
        None
    );
    assert_eq!(
        StreamableBlockKind::from_block_kind(BlockKind::ReasoningRefusal),
        None
    );
    assert_eq!(
        StreamableBlockKind::from_block_kind(BlockKind::ContextCompaction),
        None
    );

    let cap: BlockPayload<BlockRef> =
        BlockPayload::ModelCapability(Box::new(ModelCapabilityBlock {
            provider_instance_id: None,
            model_id: String::from("gpt-5"),
            wire_format: WireFormat::Responses,
            capabilities: ModelCapabilities::default(),
            learned_limits: LearnedCapabilityLimits::default(),
            sources: CapabilitySources::uniform(CapabilitySource::Inferred),
        }));
    assert_eq!(cap.kind(), BlockKind::ModelCapability);
    assert!(!cap.is_turn_trigger());

    let refusal: BlockPayload<BlockRef> = BlockPayload::ReasoningRefusal(ReasoningRefusalBlock {
        origin: ReasoningOrigin::try_new("openrouter", "openai/o3")?,
        reason: Some(String::from("foreign seal refused")),
    });
    assert_eq!(refusal.kind(), BlockKind::ReasoningRefusal);
    assert!(!refusal.is_turn_trigger());

    let compaction: BlockPayload<BlockRef> =
        BlockPayload::ContextCompaction(ContextCompactionBlock {
            cut_block_id: BlockRef::InBatch(0),
            summary: String::from("summary"),
            trigger: CompactionCause::Automatic,
            outcome: CompactionOutcome::Succeeded,
            structured_state: None,
        });
    assert_eq!(compaction.kind(), BlockKind::ContextCompaction);
    assert!(!compaction.is_turn_trigger());
    let mapped: Result<BlockPayload<BlockId>, ()> = compaction.try_map_refs(|r| match r {
        BlockRef::InBatch(0) => Ok(BlockId::new(42)),
        _ => Err(()),
    });
    assert_eq!(
        mapped,
        Ok(BlockPayload::ContextCompaction(ContextCompactionBlock {
            cut_block_id: BlockId::new(42),
            summary: String::from("summary"),
            trigger: CompactionCause::Automatic,
            outcome: CompactionOutcome::Succeeded,
            structured_state: None,
        }))
    );
    Ok(())
}
