// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::VecDeque;
use std::error::Error;
use std::fmt;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use beamshift_actor::lock_unpoison;
use beamshift_agent_protocol::{HarnessTurnEvent, InvalidSessionKey, SessionKey};
use beamshift_contracts::{
    HarnessId, InvalidHarnessId, MAX_CONVERSATION_TITLE_CHARS, ReasoningEffortLevel,
};
use beamshift_core::attachment::StoredAttachment;
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::harness_consent::HarnessConsentStore;
use beamshift_core::ledger::{
    BlockId, BlockPayload, BlockRef, ConversationId, LedgerStore, NewBlock, ReasoningEffort,
    RenderVersion, Role, StatusKind, TitleSource, TitleWriteGuard, TitleWriteOutcome,
};
use beamshift_core::manager_catalog::{CatalogModel, CatalogWriteGate, ManagerCatalogStore};
use beamshift_core::manager_session::TurnId;
use beamshift_core::model_roles::{ModelRole, ModelRolesStore, RoleModelEntry};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_harness::HarnessLayerError;
use beamshift_ledger::agency::send_admissible;
use beamshift_store::{SqliteStore, StoreError};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinError;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::agentd_bridge::{AgentdBroker, SequencedTurnEvent};
use crate::bus::ChangeHub;
use crate::guest_credentials::{GuestCredentials, GuestCredentialsError};
use crate::harness_policy::HarnessPolicy;
use crate::harness_policy::test_support::test_harness_policy;

use super::deriver::{build_isolated_title_session_spec, collect_turn_text};
use super::{
    FulfillmentThrottle, RetryDisposition, TITLE_DERIVE_INSTRUCTION, ThrottleStatus,
    TitleDeriveError, TitleDeriveFuture, TitleDeriveRequest, TitleDeriver, TitleGenerator,
    TitleGeneratorConfig, TitleProseTurn, TitleRegenerateError, build_title_prompt,
    is_auto_title_eligible, select_title_model_and_effort,
};

#[derive(Debug)]
enum TitleTestError {
    Io(std::io::Error),
    Store(StoreError),
    Layer(HarnessLayerError),
    InvalidHarness(InvalidHarnessId),
    InvalidSessionKey(InvalidSessionKey),
    GuestCredentials(GuestCredentialsError),
    Regenerate(TitleRegenerateError),
    Join(JoinError),
    MissingConversation,
}

impl fmt::Display for TitleTestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(formatter),
            Self::Store(err) => err.fmt(formatter),
            Self::Layer(err) => err.fmt(formatter),
            Self::InvalidHarness(err) => err.fmt(formatter),
            Self::InvalidSessionKey(err) => err.fmt(formatter),
            Self::GuestCredentials(err) => err.fmt(formatter),
            Self::Regenerate(err) => err.fmt(formatter),
            Self::Join(err) => err.fmt(formatter),
            Self::MissingConversation => formatter.write_str("expected conversation row to exist"),
        }
    }
}

impl Error for TitleTestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Store(err) => Some(err),
            Self::Layer(err) => Some(err),
            Self::InvalidHarness(err) => Some(err),
            Self::InvalidSessionKey(err) => Some(err),
            Self::GuestCredentials(err) => Some(err),
            Self::Regenerate(err) => Some(err),
            Self::Join(err) => Some(err),
            Self::MissingConversation => None,
        }
    }
}

impl From<std::io::Error> for TitleTestError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<StoreError> for TitleTestError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

impl From<HarnessLayerError> for TitleTestError {
    fn from(err: HarnessLayerError) -> Self {
        Self::Layer(err)
    }
}

impl From<InvalidHarnessId> for TitleTestError {
    fn from(err: InvalidHarnessId) -> Self {
        Self::InvalidHarness(err)
    }
}

impl From<InvalidSessionKey> for TitleTestError {
    fn from(err: InvalidSessionKey) -> Self {
        Self::InvalidSessionKey(err)
    }
}

impl From<GuestCredentialsError> for TitleTestError {
    fn from(err: GuestCredentialsError) -> Self {
        Self::GuestCredentials(err)
    }
}

impl From<TitleRegenerateError> for TitleTestError {
    fn from(err: TitleRegenerateError) -> Self {
        Self::Regenerate(err)
    }
}

impl From<JoinError> for TitleTestError {
    fn from(err: JoinError) -> Self {
        Self::Join(err)
    }
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, std::io::Error> {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.path) {
            tracing::warn!(
                path = %self.path.display(),
                %err,
                "failed to clean up title generator test dir"
            );
        }
    }
}

enum MockReply {
    Ready(Result<String, TitleDeriveError>),
    Gated {
        started: Arc<Notify>,
        release: Arc<Notify>,
        reply: Result<String, TitleDeriveError>,
    },
}

struct MockTitleDeriver {
    requests: StdMutex<Vec<TitleDeriveRequest>>,
    replies: StdMutex<VecDeque<MockReply>>,
    on_call: Option<Arc<Notify>>,
}

impl MockTitleDeriver {
    fn new(replies: Vec<MockReply>) -> Arc<Self> {
        Arc::new(Self {
            requests: StdMutex::new(Vec::new()),
            replies: StdMutex::new(replies.into()),
            on_call: None,
        })
    }

    fn with_notify(replies: Vec<MockReply>, on_call: Arc<Notify>) -> Arc<Self> {
        Arc::new(Self {
            requests: StdMutex::new(Vec::new()),
            replies: StdMutex::new(replies.into()),
            on_call: Some(on_call),
        })
    }

    fn take_requests(&self) -> Vec<TitleDeriveRequest> {
        std::mem::take(&mut *lock_unpoison(&self.requests))
    }
}

impl TitleDeriver for MockTitleDeriver {
    fn derive_title(
        &self,
        request: TitleDeriveRequest,
        cancel: CancellationToken,
    ) -> TitleDeriveFuture<'_> {
        drop(cancel);
        lock_unpoison(&self.requests).push(request);
        if let Some(notify) = &self.on_call {
            notify.notify_one();
        }
        let reply = lock_unpoison(&self.replies)
            .pop_front()
            .unwrap_or(MockReply::Ready(Err(TitleDeriveError::EmptyOutput)));
        Box::pin(async move {
            match reply {
                MockReply::Ready(result) => result,
                MockReply::Gated {
                    started,
                    release,
                    reply,
                } => {
                    started.notify_one();
                    release.notified().await;
                    reply
                }
            }
        })
    }
}

struct TestFixture {
    dir: TempDirGuard,
    store: Arc<SqliteStore>,
    harnesses: Arc<HarnessPolicy>,
    bus: Arc<ChangeHub>,
    project_id: ProjectId,
    pi: HarnessId,
}

impl TestFixture {
    fn open(label: &str) -> Result<Self, TitleTestError> {
        let dir = TempDirGuard::new(label)?;
        let store = Arc::new(SqliteStore::open(&dir.path)?);
        let harnesses = test_harness_policy()?;
        let (bus, tabs_changed) = ChangeHub::new();
        drop(tabs_changed);
        let project_id = ProjectId::new(format!("proj-{label}"));
        let project = store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("Title Test"),
            root_path: dir.path.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(project.id, project_id);

        let pi = HarnessId::parse("pi")?;
        let replaced = store.replace_harness_models_if_allowed(
            &pi,
            CatalogWriteGate::Unconditional,
            &[
                CatalogModel {
                    harness: pi.clone(),
                    id: String::from("pi-standard"),
                    name: String::from("Pi Standard"),
                    provider: None,
                    context: None,
                    default_effort: ReasoningEffort::High,
                    supported_efforts: vec![ReasoningEffort::Medium, ReasoningEffort::High],
                },
                CatalogModel {
                    harness: pi.clone(),
                    id: String::from("pi-compact"),
                    name: String::from("Pi Compact"),
                    provider: None,
                    context: None,
                    default_effort: ReasoningEffort::Low,
                    supported_efforts: vec![
                        ReasoningEffort::None,
                        ReasoningEffort::Low,
                        ReasoningEffort::Medium,
                    ],
                },
            ],
        )?;
        assert!(replaced);

        Ok(Self {
            dir,
            store,
            harnesses,
            bus: Arc::new(bus),
            project_id,
            pi,
        })
    }

    fn generator(
        &self,
        deriver: Arc<dyn TitleDeriver>,
    ) -> (Arc<TitleGenerator>, CancellationToken) {
        let shutdown = CancellationToken::new();
        let generator = TitleGenerator::new(TitleGeneratorConfig {
            store: Arc::clone(&self.store),
            harnesses: Arc::clone(&self.harnesses),
            bus: Arc::clone(&self.bus),
            deriver,
            shutdown: shutdown.clone(),
        });
        (generator, shutdown)
    }
}

async fn flush_dispatched(generator: &Arc<TitleGenerator>) {
    assert!(generator.tasks.close());
    generator.tasks.wait().await;
    assert!(generator.tasks.reopen());
}

#[test]
fn model_and_effort_selection_uses_configured_model_with_lowest_supported_effort()
-> Result<(), TitleTestError> {
    let pi = HarnessId::parse("pi")?;
    let models = vec![
        CatalogModel {
            harness: pi.clone(),
            id: String::from("alpha-pro"),
            name: String::from("Alpha Pro"),
            provider: None,
            context: None,
            default_effort: ReasoningEffort::High,
            supported_efforts: vec![ReasoningEffort::Low, ReasoningEffort::High],
        },
        CatalogModel {
            harness: pi.clone(),
            id: String::from("alpha-compact"),
            name: String::from("Alpha Compact"),
            provider: None,
            context: None,
            default_effort: ReasoningEffort::Medium,
            supported_efforts: vec![ReasoningEffort::None, ReasoningEffort::Medium],
        },
    ];
    assert_eq!(
        select_title_model_and_effort(&models, &pi, Some("alpha-pro")),
        Some((String::from("alpha-pro"), ReasoningEffortLevel::Low))
    );
    assert_eq!(
        select_title_model_and_effort(&models, &pi, Some("alpha-compact")),
        Some((String::from("alpha-compact"), ReasoningEffortLevel::None))
    );
    assert_eq!(
        select_title_model_and_effort(&models, &pi, Some("custom-model")),
        Some((String::from("custom-model"), ReasoningEffortLevel::None))
    );
    assert_eq!(
        select_title_model_and_effort(&models, &pi, None),
        Some((String::from("alpha-pro"), ReasoningEffortLevel::Low))
    );
    Ok(())
}

#[test]
fn fulfillment_throttle_backs_off_then_stops_until_new_ledger_blocks_arrive() {
    let throttle = FulfillmentThrottle::new();
    let conv_id = ConversationId::new(11);
    let tail = BlockId::new(40);
    let t0 = Instant::now();

    let expected_secs: [(u32, u64); 4] = [(1, 1), (2, 2), (3, 4), (4, 8)];
    let mut now = t0;
    for (expected_count, secs) in expected_secs {
        let (failures, disposition) = throttle.record_failure_at(conv_id, tail, now);
        assert_eq!(failures, expected_count);
        let expected_deadline = now + Duration::from_secs(secs);
        assert_eq!(disposition, RetryDisposition::RetryAt(expected_deadline));
        assert_eq!(
            throttle.check(conv_id, tail, now),
            ThrottleStatus::BackoffUntil(expected_deadline)
        );
        assert_eq!(
            throttle.check(conv_id, tail, expected_deadline),
            ThrottleStatus::Ready
        );
        now = expected_deadline;
    }

    let (fifth, disposition) = throttle.record_failure_at(conv_id, tail, now);
    assert_eq!(fifth, 5);
    assert_eq!(disposition, RetryDisposition::ExhaustedUntilNewBlocks);
    assert_eq!(
        throttle.check(conv_id, tail, now + Duration::from_secs(3600)),
        ThrottleStatus::Exhausted
    );

    assert_eq!(
        throttle.check(conv_id, BlockId::new(41), now),
        ThrottleStatus::Ready
    );
    let (after_new_block, next_disp) = throttle.record_failure_at(conv_id, BlockId::new(41), now);
    assert_eq!(after_new_block, 1);
    assert_eq!(
        next_disp,
        RetryDisposition::RetryAt(now + Duration::from_secs(1))
    );

    throttle.record_success(conv_id);
    assert_eq!(
        throttle.check(conv_id, BlockId::new(41), now),
        ThrottleStatus::Ready
    );
}

fn mixed_prose_and_noise_blocks(harness: &HarnessId) -> Vec<NewBlock> {
    vec![
        NewBlock::hidden(BlockPayload::ConversationConfig {
            harness: harness.as_str().to_owned(),
            model: String::from("pi-standard"),
            reasoning_effort: ReasoningEffort::High,
        }),
        NewBlock::visible(BlockPayload::Text {
            role: Role::User,
            content: String::from("Please inspect our slow database queries."),
            queued_from: None,
        }),
        NewBlock::visible(BlockPayload::Attachment {
            role: Role::User,
            attachment: StoredAttachment {
                storage_name: String::from("trace.txt"),
                display_name: String::from("trace.txt"),
                media_type: String::from("text/plain"),
                size_bytes: 64,
            },
            queued_from: None,
        }),
        NewBlock::visible(BlockPayload::Thinking {
            content: String::from("Checking query plan first"),
        }),
        NewBlock::visible(BlockPayload::ToolCall {
            call_id: String::from("call-1"),
            name: String::from("read_file"),
            input: String::from("{}"),
            interactive: false,
        }),
        NewBlock::visible(BlockPayload::ToolResult {
            call_id: String::from("call-1"),
            source_block_id: BlockRef::InBatch(4),
            content: String::from("CREATE INDEX ..."),
            render_version: RenderVersion::new(1),
        }),
        NewBlock::visible(BlockPayload::ScheduledWake {
            schedule_id: None,
            label: None,
            prompt: String::from("wake noise"),
            fired_at: 100,
        }),
        NewBlock::visible(BlockPayload::Status {
            kind: StatusKind::Interrupted { detail: None },
        }),
        NewBlock::visible(BlockPayload::Text {
            role: Role::Assistant,
            content: String::from("We should add an index on conversation_blocks."),
            queued_from: None,
        }),
    ]
}

#[tokio::test]
async fn auto_title_filters_prose_keeps_idle_chat_settled_and_runs_once()
-> Result<(), TitleTestError> {
    let fixture = TestFixture::open("prose-and-once")?;
    let deriver = MockTitleDeriver::new(vec![MockReply::Ready(Ok(String::from(
        "### **Title:** \"Database index cleanup\"",
    )))]);
    let (generator, shutdown) = fixture.generator(Arc::clone(&deriver) as Arc<dyn TitleDeriver>);

    let (conv, ids) = fixture.store.create_conversation_with_settled_blocks(
        &fixture.project_id,
        &mixed_prose_and_noise_blocks(&fixture.pi),
    )?;

    let user_block_id = ids[1];
    let retry = generator.scan_and_dispatch(Instant::now()).await;
    assert!(retry.is_none());
    flush_dispatched(&generator).await;
    generator.shutdown().await;
    shutdown.cancel();
    assert!(fixture.dir.path.exists());

    let requests = deriver.take_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].conversation_id, conv.id);
    assert_eq!(requests[0].harness, fixture.pi);
    assert_eq!(requests[0].model, "pi-standard");
    assert_eq!(requests[0].reasoning_effort, ReasoningEffortLevel::Medium);
    assert!(requests[0].require_warm_vm);
    assert!(
        requests[0]
            .prompt
            .contains("Please inspect our slow database queries.")
    );
    assert!(
        requests[0]
            .prompt
            .contains("We should add an index on conversation_blocks.")
    );
    assert!(!requests[0].prompt.contains(TITLE_DERIVE_INSTRUCTION));
    assert!(!requests[0].prompt.contains("read_file"));
    assert!(!requests[0].prompt.contains("Checking query plan first"));
    assert!(!requests[0].prompt.contains("wake noise"));

    let blocks = fixture.store.list_blocks(conv.id)?;
    assert!(!is_auto_title_eligible(&blocks));
    assert!(matches!(
        blocks.last().map(|block| &block.payload),
        Some(BlockPayload::Title {
            title,
            source: TitleSource::Auto,
            source_block_id,
        }) if title == "Database index cleanup" && *source_block_id == Some(user_block_id)
    ));

    let refreshed = fixture
        .store
        .get_conversation(conv.id)?
        .ok_or(TitleTestError::MissingConversation)?;
    let last_block_id = blocks
        .last()
        .ok_or(TitleTestError::MissingConversation)?
        .id
        .as_i64();
    assert_eq!(refreshed.last_processed_block_id, last_block_id);

    let summaries = fixture
        .store
        .list_conversation_summaries(&fixture.project_id)?;
    assert_eq!(
        summaries[0].title.as_deref(),
        Some("Database index cleanup")
    );
    Ok(())
}

#[tokio::test]
async fn agentic_chat_with_many_tool_calls_still_gets_auto_titled_and_bounds_excerpt()
-> Result<(), TitleTestError> {
    let fixture = TestFixture::open("agentic-tools")?;
    let deriver = MockTitleDeriver::new(vec![MockReply::Ready(Ok(String::from(
        "Fix scheduler race condition",
    )))]);
    let (generator, shutdown) = fixture.generator(Arc::clone(&deriver) as Arc<dyn TitleDeriver>);

    let mut blocks = vec![NewBlock::visible(BlockPayload::Text {
        role: Role::User,
        content: String::from("Find and fix the scheduler race condition"),
        queued_from: None,
    })];
    for idx in 0..12 {
        let call_idx = blocks.len();
        blocks.push(NewBlock::visible(BlockPayload::ToolCall {
            call_id: format!("call-{idx}"),
            name: String::from("grep"),
            input: String::from("{}"),
            interactive: false,
        }));
        blocks.push(NewBlock::visible(BlockPayload::ToolResult {
            call_id: format!("call-{idx}"),
            source_block_id: BlockRef::InBatch(call_idx),
            content: String::from("match"),
            render_version: RenderVersion::new(1),
        }));
    }
    blocks.push(NewBlock::visible(BlockPayload::Text {
        role: Role::Assistant,
        content: String::from("Fixed the lock ordering race in scheduler."),
        queued_from: None,
    }));

    let (conv, ids) = fixture
        .store
        .create_conversation_with_settled_blocks(&fixture.project_id, &blocks)?;
    assert_eq!(ids.len(), 26);

    let retry = generator.scan_and_dispatch(Instant::now()).await;
    assert!(retry.is_none());
    flush_dispatched(&generator).await;

    let summaries = fixture
        .store
        .list_conversation_summaries(&fixture.project_id)?;
    assert_eq!(
        summaries[0].title.as_deref(),
        Some("Fix scheduler race condition")
    );

    let long_prose: Vec<TitleProseTurn> = (0..10)
        .map(|idx| TitleProseTurn {
            role: if idx % 2 == 0 {
                Role::User
            } else {
                Role::Assistant
            },
            content: format!("Turn {idx} {}", "z".repeat(1_500)),
        })
        .collect();
    let bounded = build_title_prompt(&long_prose);
    assert!(bounded.contains("Turn 0"));
    assert!(bounded.contains("Turn 1"));
    assert!(bounded.contains("Turn 8"));
    assert!(bounded.contains("Turn 9"));
    assert!(!bounded.contains("Turn 4"));
    assert!(bounded.chars().count() < 4_500);

    let refreshed = fixture
        .store
        .get_conversation(conv.id)?
        .ok_or(TitleTestError::MissingConversation)?;
    assert!(send_admissible(
        &refreshed,
        &fixture.store.list_blocks(conv.id)?
    ));

    generator.shutdown().await;
    shutdown.cancel();
    Ok(())
}

#[tokio::test]
async fn auto_title_guards_assistant_spoken_and_existing_manual_title() -> Result<(), TitleTestError>
{
    let fixture = TestFixture::open("policy-guards")?;
    let deriver = MockTitleDeriver::new(Vec::new());
    let (generator, shutdown) = fixture.generator(Arc::clone(&deriver) as Arc<dyn TitleDeriver>);

    let (user_only, user_only_ids) = fixture.store.create_conversation_with_blocks(
        &fixture.project_id,
        &[NewBlock::visible(BlockPayload::Text {
            role: Role::User,
            content: String::from("Hello"),
            queued_from: None,
        })],
    )?;
    assert_eq!(user_only_ids.len(), 1);
    assert!(!is_auto_title_eligible(
        &fixture.store.list_blocks(user_only.id)?
    ));

    let (manual_conv, manual_ids) = fixture.store.create_conversation_with_blocks(
        &fixture.project_id,
        &[
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("Plan sprint"),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("Sure, here is the plan."),
                queued_from: None,
            }),
            NewBlock::hidden(BlockPayload::Title {
                title: String::from("Sprint planning"),
                source: TitleSource::Manual,
                source_block_id: None,
            }),
        ],
    )?;
    assert_eq!(manual_ids.len(), 3);
    assert!(!is_auto_title_eligible(
        &fixture.store.list_blocks(manual_conv.id)?
    ));

    let retry = generator.scan_and_dispatch(Instant::now()).await;
    assert!(retry.is_none());
    flush_dispatched(&generator).await;
    generator.shutdown().await;
    shutdown.cancel();

    assert!(deriver.take_requests().is_empty());
    Ok(())
}

#[tokio::test]
async fn auto_title_backs_off_and_run_loop_wakes_on_retry_deadline() -> Result<(), TitleTestError> {
    let fixture = TestFixture::open("run-loop-retry")?;
    let called = Arc::new(Notify::new());
    let deriver = MockTitleDeriver::with_notify(
        vec![
            MockReply::Ready(Err(TitleDeriveError::ConnectionClosed)),
            MockReply::Ready(Ok(String::from("Recovered via run loop"))),
        ],
        Arc::clone(&called),
    );
    let (generator, shutdown) = fixture.generator(Arc::clone(&deriver) as Arc<dyn TitleDeriver>);

    let (conv, ids) = fixture.store.create_conversation_with_settled_blocks(
        &fixture.project_id,
        &[
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("Debug timeout"),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("Checking timeouts."),
                queued_from: None,
            }),
        ],
    )?;
    assert_eq!(ids.len(), 2);

    let loop_handle = generator.spawn();
    fixture.bus.push(ChangeSignal::new(ChangeTopic::Ledger));

    called.notified().await;
    called.notified().await;

    let mut titled = None;
    for _ in 0..50 {
        let summaries = fixture
            .store
            .list_conversation_summaries(&fixture.project_id)?;
        if let Some(title) = summaries
            .into_iter()
            .find(|item| item.conversation_id == conv.id)
            .and_then(|item| item.title)
            && title == "Recovered via run loop"
        {
            titled = Some(title);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(titled.as_deref(), Some("Recovered via run loop"));

    shutdown.cancel();
    loop_handle.await?;
    generator.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn manual_rename_during_in_flight_auto_title_is_never_overwritten()
-> Result<(), TitleTestError> {
    let fixture = TestFixture::open("manual-race")?;
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let deriver = MockTitleDeriver::new(vec![MockReply::Gated {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
        reply: Ok(String::from("Late auto title")),
    }]);
    let (generator, shutdown) = fixture.generator(Arc::clone(&deriver) as Arc<dyn TitleDeriver>);

    let (conv, ids) = fixture.store.create_conversation_with_settled_blocks(
        &fixture.project_id,
        &[
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("Rename race test"),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("Working on it."),
                queued_from: None,
            }),
        ],
    )?;
    assert_eq!(ids.len(), 2);

    let retry = generator.scan_and_dispatch(Instant::now()).await;
    assert!(retry.is_none());
    started.notified().await;

    let manual_outcome = fixture.store.append_title_block(
        conv.id,
        Some(&fixture.project_id),
        "User chosen title",
        TitleSource::Manual,
        None,
        TitleWriteGuard::Unconditional,
    )?;
    assert!(matches!(manual_outcome, TitleWriteOutcome::Written(_)));

    release.notify_one();
    flush_dispatched(&generator).await;
    generator.shutdown().await;
    shutdown.cancel();

    let blocks = fixture.store.list_blocks(conv.id)?;
    let titles: Vec<&str> = blocks
        .iter()
        .filter_map(|block| match &block.payload {
            BlockPayload::Title { title, .. } => Some(title.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(titles, vec!["User chosen title"]);

    let summaries = fixture
        .store
        .list_conversation_summaries(&fixture.project_id)?;
    assert_eq!(summaries[0].title.as_deref(), Some("User chosen title"));
    Ok(())
}

#[tokio::test]
async fn explicit_regenerate_validates_prose_consent_and_truncates_overlong_output()
-> Result<(), TitleTestError> {
    let fixture = TestFixture::open("regenerate")?;
    let overlong_reply = format!("{} tail", "word ".repeat(35));
    let deriver = MockTitleDeriver::new(vec![MockReply::Ready(Ok(overlong_reply))]);
    let (generator, shutdown) = fixture.generator(Arc::clone(&deriver) as Arc<dyn TitleDeriver>);

    let empty = fixture.store.create_conversation(&fixture.project_id)?;
    let empty_err = generator
        .regenerate_title(
            &fixture.project_id,
            empty.id,
            beamshift_core::ledger::ConversationKind::Manager,
        )
        .await;
    assert!(matches!(empty_err, Err(TitleRegenerateError::NoProse)));

    let (unconsented_conv, unconsented_ids) = fixture.store.create_conversation_with_blocks(
        &fixture.project_id,
        &[
            NewBlock::hidden(BlockPayload::ConversationConfig {
                harness: String::from("cc"),
                model: String::from("model-nonfree"),
                reasoning_effort: ReasoningEffort::Medium,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("Hello"),
                queued_from: None,
            }),
        ],
    )?;
    assert_eq!(unconsented_ids.len(), 2);
    let consent_err = generator
        .regenerate_title(
            &fixture.project_id,
            unconsented_conv.id,
            beamshift_core::ledger::ConversationKind::Manager,
        )
        .await;
    assert!(matches!(
        consent_err,
        Err(TitleRegenerateError::HarnessConsentRequired { .. })
    ));

    let (long_conv, long_ids) = fixture.store.create_conversation_with_settled_blocks(
        &fixture.project_id,
        &[
            NewBlock::hidden(BlockPayload::Title {
                title: String::from("Old title"),
                source: TitleSource::Manual,
                source_block_id: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("Turn 0"),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("Turn 1"),
                queued_from: None,
            }),
        ],
    )?;
    assert_eq!(long_ids.len(), 3);
    let regenerated = generator
        .regenerate_title(
            &fixture.project_id,
            long_conv.id,
            beamshift_core::ledger::ConversationKind::Manager,
        )
        .await?;
    assert!(regenerated.chars().count() <= MAX_CONVERSATION_TITLE_CHARS);
    assert!(!regenerated.is_empty());

    let requests = deriver.take_requests();
    assert_eq!(requests.len(), 1);
    assert!(!requests[0].require_warm_vm);

    generator.shutdown().await;
    shutdown.cancel();
    Ok(())
}

#[tokio::test]
async fn isolated_deriver_spec_disables_tools_and_collect_turn_text_aborts_on_tools_and_keeps_final_stream()
-> Result<(), TitleTestError> {
    let pi = HarnessId::parse("pi")?;
    let request = TitleDeriveRequest {
        conversation_id: ConversationId::new(7),
        project_id: Some(ProjectId::new("proj-iso")),
        harness: pi.clone(),
        model: String::from("pi-standard"),
        reasoning_effort: ReasoningEffortLevel::None,
        prompt: String::from("Conversation:\n\nUser:\nFix bug"),
        require_warm_vm: true,
    };
    let run_uuid = Uuid::new_v4();
    let spec = build_isolated_title_session_spec(run_uuid, &request);
    assert_eq!(spec.harness, pi);
    assert_eq!(
        spec.cwd,
        format!("/tmp/beamshift-title-gen/{run_uuid}/work")
    );
    assert_eq!(
        spec.session_dir,
        format!("/tmp/beamshift-title-gen/{run_uuid}/session")
    );
    assert!(spec.tool_policy.disable_tools);
    assert!(spec.tool_policy.disable_subagents);
    assert_eq!(spec.mcp_config_path, None);
    assert_eq!(
        spec.system_prompt_append.as_deref(),
        Some(TITLE_DERIVE_INSTRUCTION)
    );

    let dir = TempDirGuard::new("title-deriver-collect")?;
    let guest_credentials = GuestCredentials::start(dir.path.join("creds")).await?;
    let agentd = AgentdBroker::new(
        String::from("ws://127.0.0.1:0/agentd"),
        guest_credentials.handle(),
    );
    let peer_id = Uuid::new_v4();
    let session_key = SessionKey::parse("title-gen-test")?;
    let turn_id = TurnId::new("turn-1");
    let cancel = CancellationToken::new();

    let (tx, rx) = mpsc::channel(8);
    assert!(
        tx.send(SequencedTurnEvent {
            event_seq: None,
            event: HarnessTurnEvent::ToolCallStart {
                stream_id: String::from("s1"),
                call_id: String::from("c1"),
                name: String::from("shell"),
            },
        })
        .await
        .is_ok()
    );
    let tool_err = collect_turn_text(&agentd, peer_id, &session_key, &turn_id, rx, &cancel).await;
    assert!(matches!(
        tool_err,
        Err(TitleDeriveError::UnexpectedToolUse { name }) if name == "shell"
    ));

    let (tx2, rx2) = mpsc::channel(8);
    for ev in [
        HarnessTurnEvent::TextStart {
            stream_id: String::from("draft"),
        },
        HarnessTurnEvent::TextDelta {
            stream_id: String::from("draft"),
            delta: String::from("Thinking about title"),
        },
        HarnessTurnEvent::TextEnd {
            stream_id: String::from("draft"),
            content: String::from("Thinking about title"),
        },
        HarnessTurnEvent::TextStart {
            stream_id: String::from("final"),
        },
        HarnessTurnEvent::TextEnd {
            stream_id: String::from("final"),
            content: String::from("Concise final title"),
        },
        HarnessTurnEvent::TurnCompleted { cancelled: false },
    ] {
        assert!(
            tx2.send(SequencedTurnEvent {
                event_seq: None,
                event: ev,
            })
            .await
            .is_ok()
        );
    }
    let final_only =
        collect_turn_text(&agentd, peer_id, &session_key, &turn_id, rx2, &cancel).await;
    assert!(matches!(final_only, Ok(ref text) if text == "Concise final title"));
    Ok(())
}

fn override_test_conversation_blocks(harness: &HarnessId) -> Vec<NewBlock> {
    vec![
        NewBlock::hidden(BlockPayload::ConversationConfig {
            harness: harness.as_str().to_owned(),
            model: String::from("pi-standard"),
            reasoning_effort: ReasoningEffort::High,
        }),
        NewBlock::visible(BlockPayload::Text {
            role: Role::User,
            content: String::from("Investigate cache eviction latency."),
            queued_from: None,
        }),
        NewBlock::visible(BlockPayload::Text {
            role: Role::Assistant,
            content: String::from("Profiling the eviction queue now."),
            queued_from: None,
        }),
    ]
}

fn seed_cc_title_model(fixture: &TestFixture) -> Result<HarnessId, TitleTestError> {
    let cc = HarnessId::parse("cc")?;
    assert!(fixture.store.set_stored_harness_consent(&cc, true)?);
    assert!(fixture.store.replace_harness_models_if_allowed(
        &cc,
        CatalogWriteGate::RequireStoredConsent,
        &[CatalogModel {
            harness: cc.clone(),
            id: String::from("claude-haiku-4-5"),
            name: String::from("Claude Haiku"),
            provider: None,
            context: None,
            default_effort: ReasoningEffort::Medium,
            supported_efforts: vec![ReasoningEffort::Low, ReasoningEffort::Medium],
        }],
    )?);
    Ok(cc)
}

fn assert_derive_request(
    req: &TitleDeriveRequest,
    conv_id: ConversationId,
    harness: &HarnessId,
    model: &str,
    effort: ReasoningEffortLevel,
    require_warm_vm: bool,
) {
    assert_eq!(req.conversation_id, conv_id);
    assert_eq!(&req.harness, harness);
    assert_eq!(req.model, model);
    assert_eq!(req.reasoning_effort, effort);
    assert_eq!(req.require_warm_vm, require_warm_vm);
}

#[tokio::test]
async fn title_override_routes_default_and_configured_auto_and_regenerate()
-> Result<(), TitleTestError> {
    let fixture = TestFixture::open("title-override")?;
    let cc = seed_cc_title_model(&fixture)?;
    let deriver = MockTitleDeriver::new(vec![
        MockReply::Ready(Ok(String::from("Default conversation model title"))),
        MockReply::Ready(Ok(String::from("Override auto title"))),
        MockReply::Ready(Ok(String::from("Override manual title"))),
        MockReply::Ready(Ok(String::from("Custom slug override title"))),
    ]);
    let (generator, shutdown) = fixture.generator(Arc::clone(&deriver) as Arc<dyn TitleDeriver>);

    let (default_conv, default_ids) = fixture.store.create_conversation_with_settled_blocks(
        &fixture.project_id,
        &override_test_conversation_blocks(&fixture.pi),
    )?;
    assert_eq!(default_ids.len(), 3);
    assert!(generator.scan_and_dispatch(Instant::now()).await.is_none());
    flush_dispatched(&generator).await;

    fixture.store.set_model_role_default(
        ModelRole::TitleGeneration,
        &[
            RoleModelEntry::Specific {
                harness: cc.clone(),
                model_id: String::from("claude-haiku-4-5"),
                reasoning_effort: ReasoningEffort::Low,
            },
            RoleModelEntry::SameAsConversation,
        ],
    )?;
    let (override_conv, override_ids) = fixture.store.create_conversation_with_settled_blocks(
        &fixture.project_id,
        &override_test_conversation_blocks(&fixture.pi),
    )?;
    assert_eq!(override_ids.len(), 3);
    assert!(generator.scan_and_dispatch(Instant::now()).await.is_none());
    flush_dispatched(&generator).await;

    let regenerated = generator
        .regenerate_title(
            &fixture.project_id,
            override_conv.id,
            beamshift_core::ledger::ConversationKind::Manager,
        )
        .await?;
    assert_eq!(regenerated, "Override manual title");

    fixture.store.set_model_role_default(
        ModelRole::TitleGeneration,
        &[
            RoleModelEntry::Specific {
                harness: cc.clone(),
                model_id: String::from("anthropic/claude-custom-fast"),
                reasoning_effort: ReasoningEffort::None,
            },
            RoleModelEntry::SameAsConversation,
        ],
    )?;
    let custom_regen = generator
        .regenerate_title(
            &fixture.project_id,
            override_conv.id,
            beamshift_core::ledger::ConversationKind::Manager,
        )
        .await?;
    assert_eq!(custom_regen, "Custom slug override title");

    let requests = deriver.take_requests();
    assert_eq!(requests.len(), 4);
    assert_derive_request(
        &requests[0],
        default_conv.id,
        &fixture.pi,
        "pi-standard",
        ReasoningEffortLevel::Medium,
        true,
    );
    assert_derive_request(
        &requests[1],
        override_conv.id,
        &cc,
        "claude-haiku-4-5",
        ReasoningEffortLevel::Low,
        true,
    );
    assert_derive_request(
        &requests[2],
        override_conv.id,
        &cc,
        "claude-haiku-4-5",
        ReasoningEffortLevel::Low,
        false,
    );
    assert_derive_request(
        &requests[3],
        override_conv.id,
        &cc,
        "anthropic/claude-custom-fast",
        ReasoningEffortLevel::None,
        false,
    );

    generator.shutdown().await;
    shutdown.cancel();
    Ok(())
}

#[tokio::test]
async fn title_override_falls_back_to_conversation_model_when_harness_revoked()
-> Result<(), TitleTestError> {
    let fixture = TestFixture::open("title-override-revoked")?;
    let cc = seed_cc_title_model(&fixture)?;
    let deriver = MockTitleDeriver::new(vec![
        MockReply::Ready(Ok(String::from("Revoked auto fallback title"))),
        MockReply::Ready(Ok(String::from("Revoked manual fallback title"))),
    ]);
    let (generator, shutdown) = fixture.generator(Arc::clone(&deriver) as Arc<dyn TitleDeriver>);

    fixture.store.set_model_role_default(
        ModelRole::TitleGeneration,
        &[
            RoleModelEntry::Specific {
                harness: cc.clone(),
                model_id: String::from("claude-haiku-4-5"),
                reasoning_effort: ReasoningEffort::Low,
            },
            RoleModelEntry::SameAsConversation,
        ],
    )?;
    fixture.store.revoke_stored_harness_consents(&[cc])?;

    let (fallback_conv, fallback_ids) = fixture.store.create_conversation_with_settled_blocks(
        &fixture.project_id,
        &override_test_conversation_blocks(&fixture.pi),
    )?;
    assert_eq!(fallback_ids.len(), 3);
    assert!(generator.scan_and_dispatch(Instant::now()).await.is_none());
    flush_dispatched(&generator).await;

    let regenerated = generator
        .regenerate_title(
            &fixture.project_id,
            fallback_conv.id,
            beamshift_core::ledger::ConversationKind::Manager,
        )
        .await?;
    assert_eq!(regenerated, "Revoked manual fallback title");

    let requests = deriver.take_requests();
    assert_eq!(requests.len(), 2);
    assert_derive_request(
        &requests[0],
        fallback_conv.id,
        &fixture.pi,
        "pi-standard",
        ReasoningEffortLevel::Medium,
        true,
    );
    assert_derive_request(
        &requests[1],
        fallback_conv.id,
        &fixture.pi,
        "pi-standard",
        ReasoningEffortLevel::Medium,
        false,
    );

    generator.shutdown().await;
    shutdown.cancel();
    Ok(())
}

#[tokio::test]
async fn title_override_handles_unregistered_harness_and_conversations_without_config_block()
-> Result<(), TitleTestError> {
    let fixture = TestFixture::open("title-override-unregistered")?;
    let cc = seed_cc_title_model(&fixture)?;
    let ghost = HarnessId::parse("ghost")?;
    let deriver = MockTitleDeriver::new(vec![
        MockReply::Ready(Ok(String::from("Unregistered fallback auto title"))),
        MockReply::Ready(Ok(String::from("Unregistered fallback manual title"))),
        MockReply::Ready(Ok(String::from("Configless override title"))),
    ]);
    let (generator, shutdown) = fixture.generator(Arc::clone(&deriver) as Arc<dyn TitleDeriver>);

    let prose_only_blocks = vec![
        NewBlock::visible(BlockPayload::Text {
            role: Role::User,
            content: String::from("Summarize migration steps."),
            queued_from: None,
        }),
        NewBlock::visible(BlockPayload::Text {
            role: Role::Assistant,
            content: String::from("Here are the migration steps."),
            queued_from: None,
        }),
    ];

    fixture.store.set_model_role_default(
        ModelRole::TitleGeneration,
        &[
            RoleModelEntry::Specific {
                harness: ghost,
                model_id: String::from("ghost-model"),
                reasoning_effort: ReasoningEffort::Low,
            },
            RoleModelEntry::SameAsConversation,
        ],
    )?;
    let (conv, ids) = fixture
        .store
        .create_conversation_with_settled_blocks(&fixture.project_id, &prose_only_blocks)?;
    assert_eq!(ids.len(), 2);
    assert!(generator.scan_and_dispatch(Instant::now()).await.is_none());
    flush_dispatched(&generator).await;

    let regenerated = generator
        .regenerate_title(
            &fixture.project_id,
            conv.id,
            beamshift_core::ledger::ConversationKind::Manager,
        )
        .await?;
    assert_eq!(regenerated, "Unregistered fallback manual title");

    fixture.store.set_model_role_default(
        ModelRole::TitleGeneration,
        &[
            RoleModelEntry::Specific {
                harness: cc.clone(),
                model_id: String::from("claude-haiku-4-5"),
                reasoning_effort: ReasoningEffort::Low,
            },
            RoleModelEntry::SameAsConversation,
        ],
    )?;
    let override_regen = generator
        .regenerate_title(
            &fixture.project_id,
            conv.id,
            beamshift_core::ledger::ConversationKind::Manager,
        )
        .await?;
    assert_eq!(override_regen, "Configless override title");

    let requests = deriver.take_requests();
    assert_eq!(requests.len(), 3);
    assert_derive_request(
        &requests[0],
        conv.id,
        &fixture.pi,
        "pi-standard",
        ReasoningEffortLevel::Medium,
        true,
    );
    assert_derive_request(
        &requests[1],
        conv.id,
        &fixture.pi,
        "pi-standard",
        ReasoningEffortLevel::Medium,
        false,
    );
    assert_derive_request(
        &requests[2],
        conv.id,
        &cc,
        "claude-haiku-4-5",
        ReasoningEffortLevel::Low,
        false,
    );

    generator.shutdown().await;
    shutdown.cancel();
    Ok(())
}

#[tokio::test]
async fn title_fallback_respects_model_curation_and_allowlist() -> Result<(), TitleTestError> {
    use beamshift_core::model_curation::{DiscoveredModelOverrideSpec, ModelCurationStore};

    let fixture = TestFixture::open("curation-fallback")?;
    let deriver = MockTitleDeriver::new(vec![
        MockReply::Ready(Ok(String::from("Fallback Allowed Title"))),
        MockReply::Ready(Ok(String::from("Should Not Be Used"))),
    ]);
    let (generator, shutdown) = fixture.generator(Arc::clone(&deriver) as Arc<dyn TitleDeriver>);

    let blocks = vec![
        NewBlock::hidden(BlockPayload::ConversationConfig {
            harness: fixture.pi.as_str().to_owned(),
            model: String::from("pi-standard"),
            reasoning_effort: ReasoningEffort::High,
        }),
        NewBlock::visible(BlockPayload::Text {
            role: Role::User,
            content: String::from("Audit curation fallback"),
            queued_from: None,
        }),
        NewBlock::visible(BlockPayload::Text {
            role: Role::Assistant,
            content: String::from("Done auditing."),
            queued_from: None,
        }),
    ];

    let (conv, _) = fixture
        .store
        .create_conversation_with_settled_blocks(&fixture.project_id, &blocks)?;

    let disabled =
        fixture
            .store
            .upsert_discovered_model_override(&DiscoveredModelOverrideSpec {
                harness: fixture.pi.clone(),
                model_id: String::from("pi-standard"),
                enabled: Some(false),
                display_name: None,
            })?;
    assert!(disabled.is_explicitly_disabled(&fixture.pi, "pi-standard"));

    let title = generator
        .regenerate_title(
            &fixture.project_id,
            conv.id,
            beamshift_core::ledger::ConversationKind::Manager,
        )
        .await?;
    assert_eq!(title, "Fallback Allowed Title");

    let requests = deriver.take_requests();
    assert_eq!(requests.len(), 1);
    assert_derive_request(
        &requests[0],
        conv.id,
        &fixture.pi,
        "pi-compact",
        ReasoningEffortLevel::None,
        false,
    );

    let strict = fixture.store.set_model_curation_enforce_allowlist(true)?;
    assert!(strict.enforce_allowlist);
    let blocked = generator
        .regenerate_title(
            &fixture.project_id,
            conv.id,
            beamshift_core::ledger::ConversationKind::Manager,
        )
        .await;
    assert!(matches!(
        blocked,
        Err(TitleRegenerateError::InvalidSelection(
            crate::manager_catalog::CatalogSelectionError::AllowlistEmpty
        ))
    ));
    assert!(deriver.take_requests().is_empty());

    generator.shutdown().await;
    shutdown.cancel();
    Ok(())
}

#[tokio::test]
async fn title_role_chain_falls_back_on_unrecoverable_and_stops_on_transient_errors()
-> Result<(), TitleTestError> {
    let fixture = TestFixture::open("title-role-fallback")?;
    let cc = seed_cc_title_model(&fixture)?;
    let deriver = MockTitleDeriver::new(vec![
        MockReply::Ready(Err(TitleDeriveError::TurnFailed {
            message: String::from("Blocked by cyber safeguard"),
        })),
        MockReply::Ready(Ok(String::from("Fallback Recovery Title"))),
        MockReply::Ready(Err(TitleDeriveError::TurnFailed {
            message: String::from("HTTP 429 Too Many Requests"),
        })),
        MockReply::Ready(Err(TitleDeriveError::TurnFailed {
            message: String::from("HTTP 404 Not Found"),
        })),
    ]);
    let (generator, shutdown) = fixture.generator(Arc::clone(&deriver) as Arc<dyn TitleDeriver>);

    fixture.store.set_model_role_default(
        ModelRole::TitleGeneration,
        &[
            RoleModelEntry::Specific {
                harness: cc.clone(),
                model_id: String::from("claude-haiku-4-5"),
                reasoning_effort: ReasoningEffort::Low,
            },
            RoleModelEntry::SameAsConversation,
        ],
    )?;

    let (conv, _) = fixture.store.create_conversation_with_settled_blocks(
        &fixture.project_id,
        &override_test_conversation_blocks(&fixture.pi),
    )?;

    let recovered = generator
        .regenerate_title(
            &fixture.project_id,
            conv.id,
            beamshift_core::ledger::ConversationKind::Manager,
        )
        .await?;
    assert_eq!(recovered, "Fallback Recovery Title");

    let rate_limited = generator
        .regenerate_title(
            &fixture.project_id,
            conv.id,
            beamshift_core::ledger::ConversationKind::Manager,
        )
        .await;
    assert!(matches!(
        rate_limited,
        Err(TitleRegenerateError::Derive(
            TitleDeriveError::TurnFailed { .. }
        ))
    ));

    let not_found = generator
        .regenerate_title(
            &fixture.project_id,
            conv.id,
            beamshift_core::ledger::ConversationKind::Manager,
        )
        .await;
    assert!(matches!(
        not_found,
        Err(TitleRegenerateError::Derive(
            TitleDeriveError::TurnFailed { .. }
        ))
    ));

    let requests = deriver.take_requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[0].harness, cc);
    assert_eq!(requests[0].model, "claude-haiku-4-5");
    assert_eq!(requests[1].harness, fixture.pi);
    assert_eq!(requests[1].model, "pi-standard");
    assert_eq!(requests[2].harness, cc);
    assert_eq!(requests[3].harness, cc);

    generator.shutdown().await;
    shutdown.cancel();
    Ok(())
}

#[tokio::test]
async fn title_role_without_same_as_conversation_fails_closed_when_harness_revoked()
-> Result<(), TitleTestError> {
    let fixture = TestFixture::open("title-role-fail-closed")?;
    let cc = seed_cc_title_model(&fixture)?;
    let deriver = MockTitleDeriver::new(Vec::new());
    let (generator, shutdown) = fixture.generator(Arc::clone(&deriver) as Arc<dyn TitleDeriver>);

    fixture.store.set_model_role_default(
        ModelRole::TitleGeneration,
        &[RoleModelEntry::Specific {
            harness: cc.clone(),
            model_id: String::from("claude-haiku-4-5"),
            reasoning_effort: ReasoningEffort::Low,
        }],
    )?;
    fixture
        .store
        .revoke_stored_harness_consents(std::slice::from_ref(&cc))?;

    let (conv, _) = fixture.store.create_conversation_with_settled_blocks(
        &fixture.project_id,
        &override_test_conversation_blocks(&fixture.pi),
    )?;
    let outcome = generator
        .regenerate_title(
            &fixture.project_id,
            conv.id,
            beamshift_core::ledger::ConversationKind::Manager,
        )
        .await;
    assert!(matches!(
        outcome,
        Err(TitleRegenerateError::HarnessConsentRequired { harness, .. }) if harness == cc
    ));
    assert!(deriver.take_requests().is_empty());

    generator.shutdown().await;
    shutdown.cancel();
    Ok(())
}
