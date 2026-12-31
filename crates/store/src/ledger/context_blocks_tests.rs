// SPDX-License-Identifier: AGPL-3.0-only

use std::fmt::{self, Write};
use std::fs;
use std::io;
use std::path::PathBuf;

use beamshift_core::change::{ChangeScope, ChangeSignal, ChangeTopic};
use beamshift_core::ledger::{
    BlockPayload, ConversationKind, CursorAdvance, InjectedContextItem, InjectedItemKind,
    LedgerStore, NewBlock, Role, SkillInjectionPhase, SystemNoticeCategory,
};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};

use crate::{SqliteStore, StoreError};

enum ContextBlocksTestError {
    Io(io::Error),
    Store(StoreError),
    Random(getrandom::Error),
    Fmt(fmt::Error),
}

impl fmt::Debug for ContextBlocksTestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(formatter, "io error: {err}"),
            Self::Store(err) => write!(formatter, "store error: {err}"),
            Self::Random(err) => write!(formatter, "random error: {err}"),
            Self::Fmt(err) => write!(formatter, "format error: {err}"),
        }
    }
}

impl From<io::Error> for ContextBlocksTestError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<StoreError> for ContextBlocksTestError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

impl From<getrandom::Error> for ContextBlocksTestError {
    fn from(err: getrandom::Error) -> Self {
        Self::Random(err)
    }
}

impl From<fmt::Error> for ContextBlocksTestError {
    fn from(err: fmt::Error) -> Self {
        Self::Fmt(err)
    }
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Result<Self, ContextBlocksTestError> {
        let mut bytes = [0_u8; 8];
        getrandom::fill(&mut bytes)?;
        let mut suffix = String::with_capacity(16);
        for byte in bytes {
            write!(&mut suffix, "{byte:02x}")?;
        }
        let path = std::env::temp_dir().join(format!("beamshift-{prefix}-{suffix}"));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.path) {
            assert!(
                err.kind() == io::ErrorKind::NotFound,
                "failed to remove temp dir {}: {err}",
                self.path.display()
            );
        }
    }
}

fn open_seeded_store(
    prefix: &str,
) -> Result<(TempDir, SqliteStore, ProjectId), ContextBlocksTestError> {
    let dir = TempDir::new(prefix)?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = ProjectId::new("proj-context-blocks");
    let created = store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("Context Blocks"),
        root_path: dir.path.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(created.id, project_id);
    Ok((dir, store, project_id))
}

fn sample_session_items() -> Vec<InjectedContextItem> {
    vec![
        InjectedContextItem {
            id: String::from("writing-rust"),
            title: String::from("Writing Rust"),
            kind: InjectedItemKind::Skill,
            content: String::from("Use idiomatic Rust and typed errors."),
        },
        InjectedContextItem {
            id: String::from("gemini-neon"),
            title: String::from("gemini-neon"),
            kind: InjectedItemKind::ModelGuidance,
            content: String::from("Keep plans concrete."),
        },
    ]
}

fn sample_subagent_items() -> Vec<InjectedContextItem> {
    vec![
        InjectedContextItem {
            id: String::from("review-protocol"),
            title: String::from("Review Protocol"),
            kind: InjectedItemKind::ReviewProtocol,
            content: String::from("Inspect real diffs directly."),
        },
        InjectedContextItem {
            id: String::from("architecture-correctness"),
            title: String::from("Architecture & Correctness"),
            kind: InjectedItemKind::ReviewLens,
            content: String::from("Enforce layer separation."),
        },
        InjectedContextItem {
            id: String::from("verifying-work"),
            title: String::from("Verifying Work"),
            kind: InjectedItemKind::Skill,
            content: String::from("Run real verification commands."),
        },
    ]
}

#[test]
fn system_prompt_and_skill_injection_round_trip_through_create_append_and_tail()
-> Result<(), ContextBlocksTestError> {
    let (_dir, store, project_id) = open_seeded_store("ctx-roundtrip")?;
    let consumer = store.change_log().consumer();
    drop(consumer.drain());

    let session_items = sample_session_items();
    let subagent_items = sample_subagent_items();
    let (conv, created_ids) = store.create_conversation_with_blocks_for_kind(
        &project_id,
        ConversationKind::Manager,
        None,
        &[
            NewBlock::hidden(BlockPayload::SystemPrompt {
                content: String::from("You are the Beamshift session manager."),
            }),
            NewBlock::visible(BlockPayload::SkillInjection {
                phase: SkillInjectionPhase::SessionStart,
                items: session_items.clone(),
            }),
        ],
    )?;
    assert_eq!(created_ids.len(), 2);

    let signals = store.resolve_table_change_signals(consumer.drain())?;
    assert!(signals.contains(&ChangeSignal::scoped(
        ChangeTopic::Ledger,
        ChangeScope::Project(project_id.clone()),
    )));

    let appended_ids = store.append_blocks(
        conv.id,
        &[
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("Audit the ledger projection."),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::SkillInjection {
                phase: SkillInjectionPhase::TurnAddendum,
                items: Vec::new(),
            }),
            NewBlock::visible(BlockPayload::SkillInjection {
                phase: SkillInjectionPhase::SubagentStart,
                items: subagent_items.clone(),
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("Audit complete."),
                queued_from: None,
            }),
        ],
    )?;
    assert_eq!(appended_ids.len(), 4);

    let all_blocks = store.list_blocks(conv.id)?;
    assert_eq!(all_blocks.len(), 6);
    assert!(!all_blocks[0].frontend_visible);
    assert_eq!(
        all_blocks[0].payload,
        BlockPayload::SystemPrompt {
            content: String::from("You are the Beamshift session manager."),
        }
    );
    assert!(all_blocks[1].frontend_visible);
    assert_eq!(
        all_blocks[1].payload,
        BlockPayload::SkillInjection {
            phase: SkillInjectionPhase::SessionStart,
            items: session_items,
        }
    );
    assert_eq!(
        all_blocks[4].payload,
        BlockPayload::SkillInjection {
            phase: SkillInjectionPhase::SubagentStart,
            items: subagent_items.clone(),
        }
    );

    let tail_page = store.list_blocks_tail(conv.id, 3)?;
    assert!(tail_page.has_more_before);
    assert_eq!(tail_page.blocks, all_blocks[3..]);

    assert!(!store.has_visible_blocks_before(conv.id, all_blocks[1].id)?);
    assert!(store.has_visible_blocks_before(conv.id, all_blocks[2].id)?);
    let summaries =
        store.list_conversation_summaries_by_kind(&project_id, ConversationKind::Manager)?;
    assert_eq!(summaries.len(), 1);
    assert_eq!(
        summaries[0].title.as_deref(),
        Some("Audit the ledger projection.")
    );
    assert_eq!(summaries[0].preview, "Audit complete.");
    Ok(())
}

#[test]
fn system_prompt_and_skill_injection_survive_zero_copy_fork_and_parent_deletion()
-> Result<(), ContextBlocksTestError> {
    let (_dir, store, project_id) = open_seeded_store("ctx-fork")?;
    let session_items = sample_session_items();
    let (conv, ids) = store.create_conversation_with_blocks_for_kind(
        &project_id,
        ConversationKind::Manager,
        None,
        &[
            NewBlock::hidden(BlockPayload::SystemPrompt {
                content: String::from("Base role prefix."),
            }),
            NewBlock::visible(BlockPayload::SkillInjection {
                phase: SkillInjectionPhase::SessionStart,
                items: session_items.clone(),
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("Start work."),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("Done."),
                queued_from: None,
            }),
        ],
    )?;
    assert_eq!(ids.len(), 4);

    let all_blocks = store.list_blocks(conv.id)?;
    let advance = store.advance_cursor(conv.id, all_blocks[3].id)?;
    assert_eq!(advance, CursorAdvance::Advanced);

    let forked = store.fork_conversation(conv.id)?;
    assert_eq!(store.list_blocks(forked.id)?, all_blocks);

    let deleted =
        store.delete_conversation_by_kind(&project_id, ConversationKind::Manager, conv.id)?;
    assert!(deleted);
    let forked_after_delete = store.list_blocks(forked.id)?;
    assert_eq!(forked_after_delete, all_blocks);
    assert_eq!(
        forked_after_delete[1].payload,
        BlockPayload::SkillInjection {
            phase: SkillInjectionPhase::SessionStart,
            items: session_items,
        }
    );
    Ok(())
}

#[test]
fn system_notice_blocks_round_trip_all_categories_and_notify_ledger()
-> Result<(), ContextBlocksTestError> {
    let (_dir, store, project_id) = open_seeded_store("sys-notice-roundtrip")?;
    let consumer = store.change_log().consumer();
    drop(consumer.drain());

    let (conv, initial_ids) = store.create_conversation_with_blocks_for_kind(
        &project_id,
        ConversationKind::Manager,
        None,
        &[NewBlock::visible(BlockPayload::Text {
            role: Role::User,
            content: String::from("Build workspace"),
            queued_from: None,
        })],
    )?;
    assert_eq!(initial_ids.len(), 1);
    drop(consumer.drain());

    let notices: Vec<NewBlock> = SystemNoticeCategory::ALL
        .iter()
        .copied()
        .map(|category| {
            NewBlock::visible(BlockPayload::SystemNotice {
                category,
                source: String::from("PreInvocation hook"),
                content: format!("Notice payload for {}", category.as_str()),
            })
        })
        .collect();
    let appended_ids = store.append_blocks(conv.id, &notices)?;
    assert_eq!(appended_ids.len(), SystemNoticeCategory::ALL.len());

    let signals = store.resolve_table_change_signals(consumer.drain())?;
    assert!(signals.contains(&ChangeSignal::scoped(
        ChangeTopic::Ledger,
        ChangeScope::Project(project_id.clone()),
    )));

    let all_blocks = store.list_blocks(conv.id)?;
    assert_eq!(all_blocks.len(), 1 + SystemNoticeCategory::ALL.len());
    for (idx, category) in SystemNoticeCategory::ALL.iter().copied().enumerate() {
        assert!(all_blocks[idx + 1].frontend_visible);
        assert_eq!(
            all_blocks[idx + 1].payload,
            BlockPayload::SystemNotice {
                category,
                source: String::from("PreInvocation hook"),
                content: format!("Notice payload for {}", category.as_str()),
            }
        );
    }

    let incremental = store.list_blocks_after(conv.id, initial_ids[0])?;
    assert!(incremental.anchor_present);
    assert_eq!(incremental.blocks.len(), SystemNoticeCategory::ALL.len());
    assert_eq!(incremental.blocks[0], all_blocks[1]);

    let tail = store.list_blocks_tail(conv.id, 2)?;
    assert_eq!(tail.blocks.len(), 2);
    assert!(matches!(
        tail.blocks[1].payload,
        BlockPayload::SystemNotice {
            category: SystemNoticeCategory::System,
            ..
        }
    ));
    Ok(())
}
