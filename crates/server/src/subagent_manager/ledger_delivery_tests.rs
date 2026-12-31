// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Barrier};
use std::thread;

use beamshift_contracts::HarnessId;
use beamshift_core::ledger::{
    BlockPayload, CompactionCause, ConversationId, CursorAdvance, InjectedContextItem,
    InjectedItemKind, LedgerStore, NewBlock, ReasoningEffort, Role, SkillInjectionPhase,
    StatusKind,
};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::subagent::{NewSubagentRun, SubagentId, SubagentStatus, SubagentStore};
use beamshift_store::{SqliteStore, StoreError};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    ChildNotificationPersist, DeliveryStopSignals, ParentLedgerNotificationOutcome,
    PendingSubagentTurnOutcome, advance_subagent_watermark,
    persist_child_notification_to_parent_ledger, prepare_pending_subagent_turn,
};

#[derive(Debug)]
enum DeliveryTestError {
    Io(std::io::Error),
    Store(StoreError),
    Unexpected(&'static str),
}

impl fmt::Display for DeliveryTestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(formatter),
            Self::Store(err) => err.fmt(formatter),
            Self::Unexpected(msg) => formatter.write_str(msg),
        }
    }
}

impl Error for DeliveryTestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Store(err) => Some(err),
            Self::Unexpected(_) => None,
        }
    }
}

impl From<std::io::Error> for DeliveryTestError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<StoreError> for DeliveryTestError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

struct TempStoreDir {
    path: PathBuf,
}

impl TempStoreDir {
    fn new(prefix: &str) -> Result<Self, std::io::Error> {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempStoreDir {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(path = %self.path.display(), %err, "failed to remove temp store dir");
        }
    }
}

struct TestLedger {
    dir: TempStoreDir,
    store: Arc<SqliteStore>,
    project_id: ProjectId,
    conv_id: ConversationId,
}

fn open_test_ledger(prefix: &str) -> Result<TestLedger, DeliveryTestError> {
    let dir = TempStoreDir::new(prefix)?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let project_id = ProjectId::new("proj-ledger-delivery");
    let created_project = store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("Ledger Delivery Test"),
        root_path: dir.path.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(created_project.id, project_id);
    let conv_id = store.create_conversation(&project_id)?.id;
    Ok(TestLedger {
        dir,
        store,
        project_id,
        conv_id,
    })
}

fn create_test_child_subagent(
    store: &SqliteStore,
    project_id: &ProjectId,
    parent_conv_id: ConversationId,
    role: &str,
) -> Result<SubagentId, DeliveryTestError> {
    let harness = HarnessId::parse("pi")
        .map_err(|_| DeliveryTestError::Unexpected("invalid test harness id"))?;
    let run = store.create_subagent(&NewSubagentRun {
        parent_conversation_id: parent_conv_id,
        parent_subagent_id: None,
        project_id: project_id.clone(),
        role: role.to_owned(),
        task_prompt: String::from("Child task"),
        workspace_subdir: String::new(),
        harness,
        model: String::from("claude-opus-5-5"),
        reasoning_effort: ReasoningEffort::Medium,
        depth: 1,
        review_link: None,
        invocation: None,
    })?;
    Ok(run.id)
}

fn sample_start_items() -> Vec<InjectedContextItem> {
    vec![
        InjectedContextItem {
            id: String::from("writing-rust"),
            title: String::from("Writing Rust"),
            kind: InjectedItemKind::Skill,
            content: String::from("Always propagate typed errors."),
        },
        InjectedContextItem {
            id: String::from("review-protocol"),
            title: String::from("Review Protocol"),
            kind: InjectedItemKind::ReviewProtocol,
            content: String::from("Verify invariants before approving."),
        },
        InjectedContextItem {
            id: String::from("lens-concurrency"),
            title: String::from("Concurrency Lens"),
            kind: InjectedItemKind::ReviewLens,
            content: String::from("Audit every CAS loop for starvation."),
        },
    ]
}

fn active_stop_signals() -> DeliveryStopSignals {
    DeliveryStopSignals {
        cancel: CancellationToken::new(),
        detach: CancellationToken::new(),
        shutdown: CancellationToken::new(),
    }
}

#[test]
fn persist_child_notification_survives_heavy_cas_contention_without_arbitrary_cap()
-> Result<(), DeliveryTestError> {
    let TestLedger {
        dir,
        store,
        project_id,
        conv_id: parent_conv_id,
    } = open_test_ledger("beamshift-cas-contention")?;
    let initial = store.append_blocks(
        parent_conv_id,
        &[NewBlock::visible(BlockPayload::Text {
            role: Role::User,
            content: String::from("Initial coordinator prompt"),
            queued_from: None,
        })],
    )?;
    assert_eq!(initial.len(), 1);
    let advance = store.advance_cursor(parent_conv_id, initial[0])?;
    assert_eq!(advance, CursorAdvance::Advanced);

    let worker_count: i64 = 20;
    let mut child_ids = Vec::with_capacity(usize::try_from(worker_count).unwrap_or(20));
    for idx in 0..worker_count {
        let child_id = create_test_child_subagent(
            &store,
            &project_id,
            parent_conv_id,
            &format!("worker-{idx}"),
        )?;
        child_ids.push(child_id);
    }

    let barrier = Arc::new(Barrier::new(child_ids.len()));
    let shutdown = CancellationToken::new();
    let mut handles = Vec::new();

    for (idx, child_id) in child_ids.into_iter().enumerate() {
        let store_clone = Arc::clone(&store);
        let barrier_clone = Arc::clone(&barrier);
        let shutdown_clone = shutdown.clone();
        handles.push(thread::spawn(move || {
            let wait_res = barrier_clone.wait();
            tracing::debug!(
                is_leader = wait_res.is_leader(),
                idx,
                "released CAS barrier"
            );
            let input = ChildNotificationPersist {
                parent_ledger_conv_id: parent_conv_id,
                child_id,
                child_role: format!("worker-{idx}"),
                child_status: SubagentStatus::Completed,
                summary: format!("Worker {idx} done"),
                notified_at: 1_000 + i64::try_from(idx).unwrap_or_default(),
                canonical_model: String::from("claude-opus-5-5"),
            };
            persist_child_notification_to_parent_ledger(&store_clone, &input, &shutdown_clone)
        }));
    }

    for handle in handles {
        let outcome = match handle.join() {
            Ok(result) => result?,
            Err(payload) => std::panic::resume_unwind(payload),
        };
        assert!(matches!(
            outcome,
            ParentLedgerNotificationOutcome::Committed(_)
        ));
    }

    let blocks = store.list_blocks(parent_conv_id)?;
    let notification_count = blocks
        .iter()
        .filter(|block| matches!(block.payload, BlockPayload::SubagentNotification { .. }))
        .count();
    assert_eq!(
        i64::try_from(notification_count).unwrap_or_default(),
        worker_count
    );

    let guidance_count = blocks
        .iter()
        .filter(|block| {
            matches!(
                &block.payload,
                BlockPayload::SkillInjection {
                    phase: SkillInjectionPhase::ModelGuidance,
                    items,
                } if items.iter().any(|item| item.id == "claude-opus")
            )
        })
        .count();
    assert_eq!(guidance_count, 1);
    drop(dir);
    Ok(())
}

#[test]
fn persist_child_notification_stops_on_shutdown_and_missing_conversation()
-> Result<(), DeliveryTestError> {
    let ledger = open_test_ledger("beamshift-cas-shutdown")?;
    let store = &ledger.store;
    let parent_conv_id = ledger.conv_id;
    let input = ChildNotificationPersist {
        parent_ledger_conv_id: parent_conv_id,
        child_id: SubagentId::new(42),
        child_role: String::from("worker"),
        child_status: SubagentStatus::Completed,
        summary: String::from("Done"),
        notified_at: 500,
        canonical_model: String::from("claude-opus-5-5"),
    };

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert_eq!(
        persist_child_notification_to_parent_ledger(store, &input, &cancelled)?,
        ParentLedgerNotificationOutcome::ShuttingDown
    );
    assert!(store.list_blocks(parent_conv_id)?.is_empty());

    let missing_input = ChildNotificationPersist {
        parent_ledger_conv_id: ConversationId::new(999_999),
        ..input
    };
    let active = CancellationToken::new();
    assert_eq!(
        persist_child_notification_to_parent_ledger(store, &missing_input, &active)?,
        ParentLedgerNotificationOutcome::ParentConversationMissing
    );
    drop(ledger.dir);
    Ok(())
}

#[test]
fn claim_pending_steering_delivers_durable_child_notifications_and_advances_watermark()
-> Result<(), DeliveryTestError> {
    let TestLedger {
        dir,
        store,
        project_id,
        conv_id,
    } = open_test_ledger("beamshift-watermark-claim")?;
    let initial = store.append_blocks(
        conv_id,
        &[
            NewBlock::visible(BlockPayload::SkillInjection {
                phase: SkillInjectionPhase::SubagentStart,
                items: sample_start_items(),
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("Coordinate children"),
                queued_from: None,
            }),
        ],
    )?;
    let advance = store.advance_cursor(conv_id, initial[1])?;
    assert_eq!(advance, CursorAdvance::Advanced);
    let child_id = create_test_child_subagent(&store, &project_id, conv_id, "reviewer")?;

    let shutdown = CancellationToken::new();
    let committed = persist_child_notification_to_parent_ledger(
        &store,
        &ChildNotificationPersist {
            parent_ledger_conv_id: conv_id,
            child_id,
            child_role: String::from("reviewer"),
            child_status: SubagentStatus::Completed,
            summary: String::from("Found invariant bug"),
            notified_at: 700,
            canonical_model: String::from("claude-opus-5-5"),
        },
        &shutdown,
    )?;
    let ParentLedgerNotificationOutcome::Committed(committed_ids) = committed else {
        return Err(DeliveryTestError::Unexpected(
            "expected committed child notification",
        ));
    };
    let highest_committed = *committed_ids.last().unwrap_or(&initial[1]);

    let stop = active_stop_signals();
    let prepared = prepare_pending_subagent_turn(&store, conv_id, None, &stop)?;
    let PendingSubagentTurnOutcome::Prepared {
        prompt,
        through_block_id,
        ledger_mutated,
    } = prepared
    else {
        return Err(DeliveryTestError::Unexpected(
            "expected prepared pending steering prompt",
        ));
    };
    assert!(!ledger_mutated);
    assert_eq!(through_block_id, Some(highest_committed));
    assert!(prompt.contains("Found invariant bug"));
    assert!(prompt.contains("# Model Guidance"));
    assert!(prompt.contains("## claude-opus"));

    let before_dispatch_conv = store.get_conversation(conv_id)?;
    assert_eq!(
        before_dispatch_conv.map(|conv| conv.last_processed_block_id),
        Some(initial[1].as_i64())
    );
    let replay_after_detach = prepare_pending_subagent_turn(&store, conv_id, None, &stop)?;
    assert!(matches!(
        replay_after_detach,
        PendingSubagentTurnOutcome::Prepared { .. }
    ));

    advance_subagent_watermark(&store, conv_id, highest_committed)?;
    let updated_conv = store.get_conversation(conv_id)?;
    assert_eq!(
        updated_conv.map(|conv| conv.last_processed_block_id),
        Some(highest_committed.as_i64())
    );

    let second_claim = prepare_pending_subagent_turn(&store, conv_id, None, &stop)?;
    assert_eq!(second_claim, PendingSubagentTurnOutcome::NonePending);
    drop(dir);
    Ok(())
}

fn assert_subagent_start_injections(
    store: &SqliteStore,
    conv_id: ConversationId,
    expected_count: usize,
    expected_items: &[InjectedContextItem],
) -> Result<(), DeliveryTestError> {
    let blocks = store.list_blocks(conv_id)?;
    let start_injections: Vec<&[InjectedContextItem]> = blocks
        .iter()
        .filter_map(|block| match &block.payload {
            BlockPayload::SkillInjection {
                phase: SkillInjectionPhase::SubagentStart,
                items,
            } => Some(items.as_slice()),
            _ => None,
        })
        .collect();
    assert_eq!(start_injections.len(), expected_count);
    assert_eq!(start_injections.last().copied(), Some(expected_items));
    Ok(())
}

#[test]
fn compaction_reinjects_verbatim_subagent_start_context_on_nudge_and_steering()
-> Result<(), DeliveryTestError> {
    let ledger = open_test_ledger("beamshift-compaction-reinject")?;
    let store = &ledger.store;
    let conv_id = ledger.conv_id;
    let original_items = sample_start_items();
    let initial = store.append_blocks(
        conv_id,
        &[
            NewBlock::visible(BlockPayload::SkillInjection {
                phase: SkillInjectionPhase::SubagentStart,
                items: original_items.clone(),
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("Audit crate"),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Status {
                kind: StatusKind::Compacted {
                    cause: CompactionCause::Automatic,
                },
            }),
        ],
    )?;
    assert_eq!(
        store.advance_cursor(conv_id, initial[1])?,
        CursorAdvance::Advanced
    );

    let stop = active_stop_signals();
    let PendingSubagentTurnOutcome::Prepared {
        prompt: nudge_prompt,
        through_block_id: nudge_watermark,
        ledger_mutated: nudge_mutated,
    } = prepare_pending_subagent_turn(store, conv_id, Some("Nudge 1/2"), &stop)?
    else {
        return Err(DeliveryTestError::Unexpected(
            "expected committed nudge turn",
        ));
    };
    assert!(nudge_mutated);
    if let Some(block_id) = nudge_watermark {
        advance_subagent_watermark(store, conv_id, block_id)?;
    }
    for expected in [
        "# Subagent Context & Guidance",
        "Always propagate typed errors.",
        "Verify invariants before approving.",
        "Audit every CAS loop for starvation.",
    ] {
        assert!(nudge_prompt.contains(expected));
    }
    assert!(nudge_prompt.ends_with("Nudge 1/2"));
    assert_subagent_start_injections(store, conv_id, 2, &original_items)?;

    let PendingSubagentTurnOutcome::Prepared {
        prompt: plain_steer,
        through_block_id: plain_watermark,
        ledger_mutated,
    } = prepare_pending_subagent_turn(store, conv_id, Some("Keep going"), &stop)?
    else {
        return Err(DeliveryTestError::Unexpected(
            "expected prepared steering turn",
        ));
    };
    assert!(ledger_mutated);
    if let Some(block_id) = plain_watermark {
        advance_subagent_watermark(store, conv_id, block_id)?;
    }
    assert_eq!(plain_steer, "Keep going");

    let second_compaction = store.append_blocks(
        conv_id,
        &[NewBlock::visible(BlockPayload::Status {
            kind: StatusKind::Compacted {
                cause: CompactionCause::Manual,
            },
        })],
    )?;
    assert_eq!(second_compaction.len(), 1);

    let PendingSubagentTurnOutcome::Prepared {
        prompt: steer_prompt,
        through_block_id: steer_watermark,
        ledger_mutated,
    } = prepare_pending_subagent_turn(store, conv_id, Some("Check error paths"), &stop)?
    else {
        return Err(DeliveryTestError::Unexpected(
            "expected prepared post-compaction steering turn",
        ));
    };
    assert!(ledger_mutated);
    if let Some(block_id) = steer_watermark {
        advance_subagent_watermark(store, conv_id, block_id)?;
    }
    assert!(steer_prompt.contains("# Subagent Context & Guidance"));
    assert!(steer_prompt.contains("Audit every CAS loop for starvation."));
    assert!(steer_prompt.ends_with("Check error paths"));
    assert_subagent_start_injections(store, conv_id, 3, &original_items)?;
    drop(ledger.dir);
    Ok(())
}
