// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;

use axum::http::StatusCode;
use beamshift_contracts::{HarnessId, ManagerRunStage};
use beamshift_core::change::ChangeTopic;
use beamshift_core::ledger::{
    BlockPayload, ConversationId, CursorAdvance, LedgerStore, NewBlock, ReasoningEffort, Role,
    StatusKind,
};
use beamshift_core::manager_catalog::{CatalogModel, CatalogWriteGate, ManagerCatalogStore};
use beamshift_core::manager_session::{HarnessSessionId, ManagerSessionStore, VmId};
use beamshift_core::project::ProjectId;
use beamshift_isolated_vm::VmToolchain;
use beamshift_ledger::bus::AttachOutcome;
use beamshift_store::SqliteStore;
use tokio::sync::{Mutex, mpsc, watch};
use tokio_util::sync::CancellationToken;

use super::super::ManagerApiError;
use super::super::delete_conversation_tests::{
    DeleteTestError, TempDirGuard, TestManagerFixture, create_test_project,
};
use super::{
    ConversationTransferMode, TransferOutcome, TransferRequest, TransferRuntime,
    transfer_project_conversation,
};
use crate::agentd_bridge::AgentdBroker;
use crate::bus::ChangeHub;
use crate::guest_credentials::GuestCredentials;
use crate::harness_policy::test_support::test_harness_policy;
use crate::manager_attachments::{ManagerAttachmentStore, StagedAttachmentSurface};
use crate::manager_runner::ManagerRunner;
use crate::manager_vm::{ManagerVmPool, ManagerVmPoolConfig};
use crate::mcp_auth::{McpTokenBroker, load_or_create_signing_key};

fn seed_pi_catalog(store: &SqliteStore) -> Result<(), DeleteTestError> {
    let pi = HarnessId::parse("pi")?;
    let seeded = store.replace_harness_models_if_allowed(
        &pi,
        CatalogWriteGate::Unconditional,
        &[CatalogModel {
            harness: pi.clone(),
            id: String::from("pi-default"),
            name: String::from("Pi Default"),
            provider: None,
            context: None,
            default_effort: ReasoningEffort::Medium,
            supported_efforts: vec![ReasoningEffort::Medium],
        }],
    )?;
    assert!(seeded);
    Ok(())
}

fn text_block(role: Role, content: &str) -> NewBlock {
    NewBlock::visible(BlockPayload::Text {
        role,
        content: content.to_owned(),
        queued_from: None,
    })
}

fn queued_block(content: &str) -> NewBlock {
    NewBlock::hidden(BlockPayload::QueuedUserMessage {
        content: content.to_owned(),
        attachments: Vec::new(),
    })
}

fn create_settled_conversation(
    store: &SqliteStore,
    project_id: &ProjectId,
    user_text: &str,
    assistant_text: &str,
) -> Result<(ConversationId, i64), DeleteTestError> {
    let (conv, ids) = store.create_conversation_with_blocks(
        project_id,
        &[
            text_block(Role::User, user_text),
            text_block(Role::Assistant, assistant_text),
        ],
    )?;
    assert_eq!(
        store.advance_cursor(conv.id, ids[1])?,
        CursorAdvance::Advanced
    );
    Ok((conv.id, ids[1].as_i64()))
}

async fn run_fixture_transfer(
    fixture: &TestManagerFixture,
    source_project_id: ProjectId,
    conv_id: ConversationId,
    target_project_id: ProjectId,
    mode: ConversationTransferMode,
) -> Result<TransferOutcome, ManagerApiError> {
    let lifecycle_lock = Arc::new(Mutex::new(()));
    let runtime = TransferRuntime {
        store: &fixture.store,
        manager_runner: &fixture.runner,
        manager_vms: &fixture.pool,
        manager_attachments: &fixture.attachments,
        bus: &fixture.bus,
        schedule_notify: &fixture.schedule_notify,
        project_lifecycle_lock: &lifecycle_lock,
    };
    transfer_project_conversation(
        &runtime,
        TransferRequest {
            source_project_id,
            conv_id,
            target_project_id,
            mode,
        },
    )
    .await
}

fn fake_launcher_toolchain(prefix: &str) -> Result<(TempDirGuard, VmToolchain), DeleteTestError> {
    let launcher_dir = TempDirGuard::new(prefix)?;
    let launcher_script = launcher_dir.path.join("fake-launcher.sh");
    fs::write(&launcher_script, "#!/bin/sh\nexec sleep 300\n")?;
    fs::set_permissions(&launcher_script, fs::Permissions::from_mode(0o755))?;
    let mut toolchain = VmToolchain::with_default_nix();
    toolchain.launcher_bin = Some(launcher_script);
    Ok((launcher_dir, toolchain))
}

async fn start_turn_until_launching(
    fixture: &mut TestManagerFixture,
    conv_id: ConversationId,
) -> Result<tokio::task::JoinHandle<()>, DeleteTestError> {
    let (mut boot_rx, attach) = fixture.bus.attach(None);
    assert_eq!(attach, AttachOutcome::Replayed { count: 0 });
    let wake_rx = fixture.wake_rx.take().ok_or(DeleteTestError::BusClosed)?;
    let loop_handle = fixture.runner.spawn_loop(wake_rx, None);
    fixture.runner.unlatch();
    fixture.runner.wake(conv_id);
    loop {
        if fixture
            .runner
            .run_status(conv_id)
            .is_some_and(|status| status.stage == ManagerRunStage::LaunchingVm)
        {
            break;
        }
        if boot_rx.recv().await.is_none() {
            return Err(DeleteTestError::BusClosed);
        }
    }
    Ok(loop_handle)
}

fn assert_exact_topics(
    bus_rx: &mut mpsc::Receiver<
        beamshift_ledger::bus::PushEnvelope<beamshift_core::change::ChangeSignal>,
    >,
    expected: &[ChangeTopic],
) -> Result<(), DeleteTestError> {
    for expected_topic in expected {
        let Ok(envelope) = bus_rx.try_recv() else {
            return Err(DeleteTestError::BusClosed);
        };
        assert_eq!(envelope.event.topic, *expected_topic);
    }
    assert!(bus_rx.try_recv().is_err());
    Ok(())
}

fn assert_exact_ledger_signals(
    bus_rx: &mut mpsc::Receiver<
        beamshift_ledger::bus::PushEnvelope<beamshift_core::change::ChangeSignal>,
    >,
    expected_count: usize,
) -> Result<(), DeleteTestError> {
    let expected = vec![ChangeTopic::Ledger; expected_count];
    assert_exact_topics(bus_rx, &expected)
}

fn stage_queued_followups_and_files(
    fixture: &TestManagerFixture,
    conv_id: ConversationId,
) -> Result<(std::path::PathBuf, std::path::PathBuf), DeleteTestError> {
    let queued_ids = fixture.store.append_blocks(
        conv_id,
        &[
            NewBlock::hidden(BlockPayload::QueuedUserMessage {
                content: String::from("queued followup 1"),
                attachments: vec![beamshift_core::attachment::StoredAttachment {
                    storage_name: String::from("spec.txt"),
                    display_name: String::from("spec.txt"),
                    media_type: String::from("text/plain"),
                    size_bytes: 15,
                }],
            }),
            queued_block("queued followup 2"),
        ],
    )?;
    assert_eq!(queued_ids.len(), 2);

    let attachments_dir = fixture.pool.workspace_dir(conv_id).join("attachments");
    let session_dir = fixture.pool.session_dir(conv_id);
    fs::create_dir_all(&attachments_dir)?;
    fs::write(attachments_dir.join("spec.txt"), "keep attachment")?;
    fs::write(session_dir.join("state.json"), "{}")?;
    Ok((attachments_dir, session_dir))
}

#[tokio::test]
async fn move_conversation_stops_active_turn_demotes_queue_keeps_attachments_and_publishes()
-> Result<(), DeleteTestError> {
    let (launcher_dir, toolchain) = fake_launcher_toolchain("beamshift-move-active-launcher")?;
    let mut fixture =
        TestManagerFixture::with_toolchain("beamshift-move-active-turn", toolchain).await?;
    let source_project = create_test_project(
        &fixture.store,
        &uuid::Uuid::new_v4().to_string(),
        &fixture.dir.path,
    )?;
    let target_project = create_test_project(
        &fixture.store,
        &uuid::Uuid::new_v4().to_string(),
        &fixture.dir.path,
    )?;
    seed_pi_catalog(&fixture.store)?;

    let (conv, ids) = fixture.store.create_conversation_with_blocks(
        &source_project,
        &[text_block(Role::User, "active turn before move")],
    )?;
    assert_eq!(ids.len(), 1);
    let loop_handle = start_turn_until_launching(&mut fixture, conv.id).await?;
    let (attachments_dir, session_dir) = stage_queued_followups_and_files(&fixture, conv.id)?;

    let (mut transfer_rx, transfer_attach) = fixture.bus.attach(None);
    assert_eq!(transfer_attach, AttachOutcome::Replayed { count: 0 });
    let mut schedule_notified = Box::pin(Arc::clone(&fixture.schedule_notify).notified_owned());
    let pre_armed = schedule_notified.as_mut().enable();
    assert!(!pre_armed);
    let outcome = run_fixture_transfer(
        &fixture,
        source_project,
        conv.id,
        target_project.clone(),
        ConversationTransferMode::Move,
    )
    .await?;

    assert_eq!(outcome.status, StatusCode::OK);
    assert_eq!(outcome.conversation.id, conv.id);
    assert_eq!(
        outcome.conversation.project_id,
        Some(target_project.clone())
    );
    assert_eq!(outcome.conversation.parent_id, None);
    assert_eq!(
        outcome.demoted_messages,
        vec![
            String::from("queued followup 1"),
            String::from("queued followup 2"),
        ]
    );
    assert_eq!(outcome.demoted_attachments.len(), 1);
    assert_eq!(outcome.demoted_attachments[0].name, "spec.txt");
    assert_eq!(outcome.demoted_attachments[0].size_bytes, 15);
    assert!(
        fixture
            .attachments
            .claim_batch_for_owner(
                StagedAttachmentSurface::Manager,
                crate::staged_attachment_store::StagedAttachmentOwner::Project(&target_project),
                std::slice::from_ref(&outcome.demoted_attachments[0].id),
            )
            .is_ok()
    );
    assert!(!fixture.runner.is_turn_running(conv.id));
    assert!(fixture.store.get_manager_session(conv.id)?.is_none());
    assert!(!session_dir.exists());
    assert_eq!(
        fs::read_to_string(attachments_dir.join("spec.txt"))?,
        "keep attachment"
    );
    let blocks = fixture.store.list_blocks(conv.id)?;
    let last_block = blocks.last().ok_or(DeleteTestError::BusClosed)?;
    assert!(matches!(
        last_block.payload,
        BlockPayload::Status {
            kind: StatusKind::Interrupted { .. },
        }
    ));
    assert_eq!(
        outcome.conversation.inherited_block_count,
        last_block.id.as_i64()
    );
    assert_exact_topics(
        &mut transfer_rx,
        &[
            ChangeTopic::Ledger,
            ChangeTopic::Ledger,
            ChangeTopic::Ledger,
            ChangeTopic::Ledger,
            ChangeTopic::Schedules,
            ChangeTopic::Schedules,
        ],
    )?;
    schedule_notified.await;

    fixture.finish().await;
    loop_handle.await?;
    drop(launcher_dir);
    Ok(())
}

struct InvalidPoolTransferFixture {
    dir: TempDirGuard,
    store: Arc<SqliteStore>,
    bus: Arc<ChangeHub>,
    credentials: GuestCredentials,
    pool: Arc<ManagerVmPool>,
    schedule_notify: Arc<tokio::sync::Notify>,
    runner: Arc<ManagerRunner>,
    attachments: Arc<ManagerAttachmentStore>,
    lifecycle_lock: Arc<Mutex<()>>,
    shutdown: CancellationToken,
    mem_tx: watch::Sender<Option<crate::dashboard::HostMemorySample>>,
    defer_signal: beamshift_ledger::reactivity::DeferSignal,
    wake_rx: tokio::sync::mpsc::UnboundedReceiver<ConversationId>,
}

impl InvalidPoolTransferFixture {
    async fn new(prefix: &str) -> Result<Self, DeleteTestError> {
        let dir = TempDirGuard::new(prefix)?;
        let store = Arc::new(SqliteStore::open(&dir.path)?);
        let harnesses = test_harness_policy()?;
        let (bus, defer_signal) = ChangeHub::new();
        let bus = Arc::new(bus);
        let credentials = GuestCredentials::start(dir.path.join("guest-credentials")).await?;
        let cred_handle = credentials.handle();
        let agentd = Arc::new(AgentdBroker::new(
            String::from("ws://127.0.0.1:0/agentd"),
            cred_handle.clone(),
        ));
        let mcp_auth = Arc::new(McpTokenBroker::new(
            String::from("http://127.0.0.1:0/mcp"),
            load_or_create_signing_key(&dir.path)?,
            cred_handle,
        ));
        let (mem_tx, mem_rx) = watch::channel(None);
        let shutdown = CancellationToken::new();
        let invalid_pool_dir = dir
            .path
            .join(OsString::from_vec(vec![b'b', b'a', b'd', 0xff]));
        let pool = Arc::new(ManagerVmPool::new(ManagerVmPoolConfig {
            data_dir: invalid_pool_dir,
            toolchain: VmToolchain::with_default_nix(),
            store: Arc::clone(&store),
            harnesses: Arc::clone(&harnesses),
            bus: Arc::clone(&bus),
            agentd: Arc::clone(&agentd),
            mcp_auth: Arc::clone(&mcp_auth),
            memory_samples: mem_rx,
            shutdown: shutdown.clone(),
        }));
        let schedule_notify = Arc::new(tokio::sync::Notify::new());
        let (runner, wake_rx) = ManagerRunner::new(crate::manager_runner::ManagerRunnerConfig {
            store: Arc::clone(&store),
            harnesses,
            bus: Arc::clone(&bus),
            agentd,
            manager_vms: Arc::clone(&pool),
            schedule_notify: Arc::clone(&schedule_notify),
            board_notify: Arc::new(tokio::sync::Notify::new()),
            shutdown: shutdown.clone(),
        });
        let attachments = Arc::new(ManagerAttachmentStore::open_under_data_dir(&dir.path)?);
        let lifecycle_lock = Arc::new(Mutex::new(()));
        Ok(Self {
            dir,
            store,
            bus,
            credentials,
            pool,
            schedule_notify,
            runner,
            attachments,
            lifecycle_lock,
            shutdown,
            mem_tx,
            defer_signal,
            wake_rx,
        })
    }

    fn runtime(&self) -> TransferRuntime<'_> {
        TransferRuntime {
            store: &self.store,
            manager_runner: &self.runner,
            manager_vms: &self.pool,
            manager_attachments: &self.attachments,
            bus: &self.bus,
            schedule_notify: &self.schedule_notify,
            project_lifecycle_lock: &self.lifecycle_lock,
        }
    }

    async fn finish(self) {
        self.shutdown.cancel();
        self.runner.shutdown().await;
        self.pool.shutdown_all().await;
        self.credentials.shutdown().await;
        drop(self.mem_tx);
        drop(self.defer_signal);
        drop(self.wake_rx);
        drop(self.dir);
    }
}

#[tokio::test]
async fn move_conversation_aborts_without_mutating_db_when_vm_eviction_fails()
-> Result<(), DeleteTestError> {
    let fx = InvalidPoolTransferFixture::new("beamshift-move-evict-fail").await?;
    let source_project = create_test_project(&fx.store, "proj-src", &fx.dir.path)?;
    let target_project = create_test_project(&fx.store, "proj-dst", &fx.dir.path)?;

    let (conv, ids) = fx.store.create_conversation_with_blocks(
        &source_project,
        &[
            text_block(Role::User, "must remain in source"),
            queued_block("queued must stay"),
        ],
    )?;
    assert_eq!(ids.len(), 2);
    let pi = HarnessId::parse("pi")?;
    let session = fx.store.upsert_manager_session(
        conv.id,
        &pi,
        Some(&HarnessSessionId::new("sess-1")),
        Some(&VmId::parse("vm-1")?),
    )?;
    assert_eq!(session.conversation_id, conv.id);

    let runtime = fx.runtime();
    let outcome = transfer_project_conversation(
        &runtime,
        TransferRequest {
            source_project_id: source_project.clone(),
            conv_id: conv.id,
            target_project_id: target_project.clone(),
            mode: ConversationTransferMode::Move,
        },
    )
    .await;
    assert!(matches!(
        outcome,
        Err(ManagerApiError::VmEvictionFailed { id }) if id == conv.id.as_i64()
    ));
    let unchanged =
        fx.store
            .get_conversation(conv.id)?
            .ok_or(ManagerApiError::ConversationNotFound {
                id: conv.id.as_i64(),
            })?;
    assert_eq!(unchanged.project_id, Some(source_project));
    assert_eq!(fx.store.list_blocks(conv.id)?.len(), 2);
    assert!(fx.store.get_manager_session(conv.id)?.is_some());
    assert_eq!(
        fx.store.list_conversations(&target_project)?,
        [] as [beamshift_core::ledger::Conversation; 0]
    );

    fx.finish().await;
    Ok(())
}

#[tokio::test]
async fn fork_conversation_copies_top_level_regular_attachments_skips_subdirs_and_symlinks()
-> Result<(), DeleteTestError> {
    let fixture = TestManagerFixture::new("beamshift-fork-conv-ok").await?;
    let source_project = create_test_project(&fixture.store, "proj-src", &fixture.dir.path)?;
    let target_project = create_test_project(&fixture.store, "proj-dst", &fixture.dir.path)?;
    let (conv_id, tail_id) =
        create_settled_conversation(&fixture.store, &source_project, "fork me", "forked reply")?;
    let pi = HarnessId::parse("pi")?;
    let session = fixture.store.upsert_manager_session(
        conv_id,
        &pi,
        Some(&HarnessSessionId::new("sess-src")),
        Some(&VmId::parse("vm-src")?),
    )?;
    assert_eq!(session.conversation_id, conv_id);

    let outside = fixture.dir.path.join("outside-secret");
    fs::create_dir_all(&outside)?;
    fs::write(outside.join("secret.txt"), "do not leak")?;

    let src_attachments = fixture.pool.workspace_dir(conv_id).join("attachments");
    let nested_dir = src_attachments.join("nested-tree");
    fs::create_dir_all(&nested_dir)?;
    fs::write(src_attachments.join("notes.md"), "shared notes")?;
    fs::write(nested_dir.join("vm-generated.txt"), "do not copy subdir")?;
    std::os::unix::fs::symlink(
        outside.join("secret.txt"),
        src_attachments.join("escape-file.txt"),
    )?;
    std::os::unix::fs::symlink(&outside, src_attachments.join("escape-dir"))?;

    let (mut bus_rx, attach) = fixture.bus.attach(None);
    assert_eq!(attach, AttachOutcome::Replayed { count: 0 });
    let outcome = run_fixture_transfer(
        &fixture,
        source_project,
        conv_id,
        target_project.clone(),
        ConversationTransferMode::Fork,
    )
    .await?;

    assert_eq!(outcome.status, StatusCode::CREATED);
    assert_eq!(outcome.demoted_messages, [] as [std::string::String; 0]);
    let forked = outcome.conversation;
    assert_ne!(forked.id, conv_id);
    assert_eq!(forked.project_id, Some(target_project));
    assert_eq!(forked.parent_id, None);
    assert_eq!(forked.inherited_block_count, tail_id);
    assert_eq!(
        fixture.store.list_blocks(forked.id)?,
        fixture.store.list_blocks(conv_id)?
    );
    assert!(fixture.store.get_conversation(conv_id)?.is_some());
    assert!(fixture.store.get_manager_session(conv_id)?.is_some());

    let dst_attachments = fixture.pool.workspace_dir(forked.id).join("attachments");
    assert_eq!(
        fs::read_to_string(dst_attachments.join("notes.md"))?,
        "shared notes"
    );
    assert!(fs::symlink_metadata(dst_attachments.join("nested-tree")).is_err());
    assert!(fs::symlink_metadata(dst_attachments.join("escape-file.txt")).is_err());
    assert!(fs::symlink_metadata(dst_attachments.join("escape-dir")).is_err());
    assert_eq!(
        fs::read_to_string(outside.join("secret.txt"))?,
        "do not leak"
    );
    assert_exact_ledger_signals(&mut bus_rx, 1)?;

    fixture.finish().await;
    Ok(())
}

#[tokio::test]
async fn fork_conversation_rejects_same_project_and_queued_conversations()
-> Result<(), DeleteTestError> {
    let fixture = TestManagerFixture::new("beamshift-fork-same-queued").await?;
    let source_project = create_test_project(&fixture.store, "proj-src", &fixture.dir.path)?;
    let target_project = create_test_project(&fixture.store, "proj-dst", &fixture.dir.path)?;
    let (idle_conv_id, _) =
        create_settled_conversation(&fixture.store, &source_project, "settled", "reply")?;

    let same_project = run_fixture_transfer(
        &fixture,
        source_project.clone(),
        idle_conv_id,
        source_project.clone(),
        ConversationTransferMode::Fork,
    )
    .await;
    assert!(matches!(
        same_project,
        Err(ManagerApiError::SameProjectTransfer)
    ));

    let (queued_conv, queued_ids) = fixture.store.create_conversation_with_blocks(
        &source_project,
        &[
            text_block(Role::User, "done"),
            text_block(Role::Assistant, "done reply"),
            queued_block("queued message"),
        ],
    )?;
    assert_eq!(
        fixture
            .store
            .advance_cursor(queued_conv.id, queued_ids[2])?,
        CursorAdvance::Advanced
    );
    let queued_fork = run_fixture_transfer(
        &fixture,
        source_project,
        queued_conv.id,
        target_project.clone(),
        ConversationTransferMode::Fork,
    )
    .await;
    assert!(matches!(
        queued_fork,
        Err(ManagerApiError::ConversationBusy { id }) if id == queued_conv.id.as_i64()
    ));
    assert_eq!(
        fixture.store.list_conversations(&target_project)?,
        [] as [beamshift_core::ledger::Conversation; 0]
    );

    fixture.finish().await;
    Ok(())
}

#[tokio::test]
async fn fork_conversation_rejects_running_conversation() -> Result<(), DeleteTestError> {
    let (launcher_dir, toolchain) = fake_launcher_toolchain("beamshift-fork-running-launcher")?;
    let mut fixture =
        TestManagerFixture::with_toolchain("beamshift-fork-running", toolchain).await?;
    let source_project = create_test_project(&fixture.store, "proj-src", &fixture.dir.path)?;
    let target_project = create_test_project(&fixture.store, "proj-dst", &fixture.dir.path)?;
    seed_pi_catalog(&fixture.store)?;

    let (running_conv, running_ids) = fixture.store.create_conversation_with_blocks(
        &source_project,
        &[text_block(Role::User, "running now")],
    )?;
    assert_eq!(running_ids.len(), 1);
    let loop_handle = start_turn_until_launching(&mut fixture, running_conv.id).await?;

    let running_fork = run_fixture_transfer(
        &fixture,
        source_project,
        running_conv.id,
        target_project.clone(),
        ConversationTransferMode::Fork,
    )
    .await;
    assert!(matches!(
        running_fork,
        Err(ManagerApiError::ConversationBusy { id }) if id == running_conv.id.as_i64()
    ));
    assert_eq!(
        fixture.store.list_conversations(&target_project)?,
        [] as [beamshift_core::ledger::Conversation; 0]
    );

    fixture.finish().await;
    loop_handle.await?;
    drop(launcher_dir);
    Ok(())
}

#[tokio::test]
async fn fork_conversation_rolls_back_db_and_partial_dir_when_attachment_copy_fails()
-> Result<(), DeleteTestError> {
    let fixture = TestManagerFixture::new("beamshift-fork-rollback").await?;
    let source_project = create_test_project(&fixture.store, "proj-src", &fixture.dir.path)?;
    let target_project = create_test_project(&fixture.store, "proj-dst", &fixture.dir.path)?;
    let (conv_id, _) =
        create_settled_conversation(&fixture.store, &source_project, "has attachments", "done")?;

    let src_attachments = fixture.pool.workspace_dir(conv_id).join("attachments");
    fs::create_dir_all(&src_attachments)?;
    fs::write(src_attachments.join("a-first.txt"), "first")?;
    fs::write(src_attachments.join("b-conflict.txt"), "second")?;

    let predicted_fork_id = ConversationId::new(conv_id.as_i64() + 1);
    let pre_existing_dst_attachments = fixture
        .pool
        .workspace_dir(predicted_fork_id)
        .join("attachments");
    fs::create_dir_all(&pre_existing_dst_attachments)?;
    fs::write(
        pre_existing_dst_attachments.join("b-conflict.txt"),
        "already exists",
    )?;

    let (mut bus_rx, attach) = fixture.bus.attach(None);
    assert_eq!(attach, AttachOutcome::Replayed { count: 0 });
    let outcome = run_fixture_transfer(
        &fixture,
        source_project,
        conv_id,
        target_project.clone(),
        ConversationTransferMode::Fork,
    )
    .await;

    assert!(matches!(
        outcome,
        Err(ManagerApiError::AttachmentCopyFailed)
    ));
    assert_eq!(
        fixture.store.list_conversations(&target_project)?,
        [] as [beamshift_core::ledger::Conversation; 0]
    );
    assert!(fixture.store.get_conversation(predicted_fork_id)?.is_none());
    assert!(!fixture.pool.workspace_dir(predicted_fork_id).exists());
    assert!(bus_rx.try_recv().is_err());

    fixture.finish().await;
    Ok(())
}

#[tokio::test]
async fn fork_conversation_without_attachments_succeeds_without_creating_workspace()
-> Result<(), DeleteTestError> {
    let fixture = TestManagerFixture::new("beamshift-fork-no-att").await?;
    let source_project = create_test_project(&fixture.store, "proj-src", &fixture.dir.path)?;
    let target_project = create_test_project(&fixture.store, "proj-dst", &fixture.dir.path)?;
    let (conv_id, _) =
        create_settled_conversation(&fixture.store, &source_project, "no attachments", "done")?;

    let (mut bus_rx, attach) = fixture.bus.attach(None);
    assert_eq!(attach, AttachOutcome::Replayed { count: 0 });
    let outcome = run_fixture_transfer(
        &fixture,
        source_project,
        conv_id,
        target_project,
        ConversationTransferMode::Fork,
    )
    .await?;
    assert_eq!(outcome.status, StatusCode::CREATED);
    assert!(!fixture.pool.workspace_dir(outcome.conversation.id).exists());
    assert_exact_ledger_signals(&mut bus_rx, 1)?;

    fixture.finish().await;
    Ok(())
}

#[tokio::test]
async fn fork_conversation_rejects_background_work_without_active_turn()
-> Result<(), DeleteTestError> {
    use std::sync::Arc;

    use crate::manager_runner::BackgroundWorkController;
    use crate::manager_runner::liveness_tests::FakeBackgroundWork;

    let fixture = TestManagerFixture::new("beamshift-fork-bg").await?;
    let background = Arc::new(FakeBackgroundWork::default());
    fixture
        .runner
        .register_background_work(Arc::clone(&background) as Arc<dyn BackgroundWorkController>);
    let source_project = create_test_project(&fixture.store, "proj-src", &fixture.dir.path)?;
    let target_project = create_test_project(&fixture.store, "proj-dst", &fixture.dir.path)?;
    let (conv_id, _) =
        create_settled_conversation(&fixture.store, &source_project, "active bg", "done")?;

    background.set_active(conv_id, true);
    assert!(!fixture.runner.is_turn_running(conv_id));
    assert!(fixture.runner.has_background_work(conv_id));

    let fork_result = run_fixture_transfer(
        &fixture,
        source_project,
        conv_id,
        target_project.clone(),
        ConversationTransferMode::Fork,
    )
    .await;
    assert!(matches!(
        fork_result,
        Err(ManagerApiError::ConversationBusy { id }) if id == conv_id.as_i64()
    ));
    assert_eq!(
        fixture.store.list_conversations(&target_project)?,
        [] as [beamshift_core::ledger::Conversation; 0]
    );

    fixture.finish().await;
    Ok(())
}

#[tokio::test]
async fn move_conversation_stops_background_work() -> Result<(), DeleteTestError> {
    use std::sync::Arc;

    use crate::manager_runner::BackgroundWorkController;
    use crate::manager_runner::liveness_tests::FakeBackgroundWork;

    let fixture = TestManagerFixture::new("beamshift-move-bg").await?;
    let background = Arc::new(FakeBackgroundWork::default());
    fixture
        .runner
        .register_background_work(Arc::clone(&background) as Arc<dyn BackgroundWorkController>);
    let source_project = create_test_project(&fixture.store, "proj-src", &fixture.dir.path)?;
    let target_project = create_test_project(&fixture.store, "proj-dst", &fixture.dir.path)?;
    let (conv_id, _) =
        create_settled_conversation(&fixture.store, &source_project, "move bg", "done")?;

    background.set_active(conv_id, true);
    assert!(fixture.runner.has_background_work(conv_id));

    let outcome = run_fixture_transfer(
        &fixture,
        source_project,
        conv_id,
        target_project,
        ConversationTransferMode::Move,
    )
    .await?;
    assert_eq!(outcome.status, StatusCode::OK);
    assert!(!fixture.runner.has_background_work(conv_id));
    assert_eq!(background.stopped_conversations(), vec![conv_id]);

    fixture.finish().await;
    Ok(())
}
