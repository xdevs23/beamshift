// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use beamshift_core::board::{
    AuthorKind, BoardAuthor, BoardStore, NewMilestone, NewTask, TaskId, TaskStatus,
};
use beamshift_core::board_comment::{NewTaskComment, TaskCommentRejection};
use beamshift_core::board_draft::{
    BoardDraft, BoardDraftRejection, DraftDecision, DraftDecisionAction, DraftKind, DraftTarget,
    NewBoardDraft,
};
use beamshift_core::board_event::BoardEventActor;
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::ledger::{
    BlockPayload, Conversation, ConversationId, LedgerStore, NewBlock, Role, StatusKind,
};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_harness::HarnessLayerError;
use beamshift_isolated_vm::VmToolchain;
use beamshift_ledger::reactivity::DeferSignal;
use beamshift_store::{SqliteStore, StoreError};
use tokio::sync::{Notify, mpsc, watch};
use tokio::task;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::agentd_bridge::AgentdBroker;
use crate::board_events_api::pm_flush::{
    FlushOutcome, build_pm_principal, flush_board_notifications_for_conversation,
};
use crate::bus::ChangeHub;
use crate::clock::current_unix_millis;
use crate::dashboard::HostMemorySample;
use crate::guest_credentials::{GuestCredentials, GuestCredentialsError};
use crate::harness_policy::test_support::test_harness_policy;
use crate::manager_runner::liveness_tests::FakeBackgroundWork;
use crate::manager_runner::{BackgroundWorkController, ManagerRunner, ManagerRunnerConfig};
use crate::manager_vm::{ManagerVmPool, ManagerVmPoolConfig};
use crate::mcp_auth::{McpAuthError, McpTokenBroker, load_or_create_signing_key};

use super::{BoardNotifier, BoardNotifierConfig};

#[derive(Debug)]
enum BoardNotifierTestError {
    Io(io::Error),
    Store(StoreError),
    HarnessLayer(HarnessLayerError),
    Credentials(GuestCredentialsError),
    McpAuth(McpAuthError),
    Comment(TaskCommentRejection),
    Draft(BoardDraftRejection),
    Join(task::JoinError),
    MissingConversation(ConversationId),
    UnexpectedWakeClosed,
    UnexpectedBlock(&'static str),
}

impl fmt::Display for BoardNotifierTestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(formatter),
            Self::Store(err) => err.fmt(formatter),
            Self::HarnessLayer(err) => err.fmt(formatter),
            Self::Credentials(err) => err.fmt(formatter),
            Self::McpAuth(err) => err.fmt(formatter),
            Self::Comment(err) => err.fmt(formatter),
            Self::Draft(err) => err.fmt(formatter),
            Self::Join(err) => err.fmt(formatter),
            Self::MissingConversation(id) => {
                write!(formatter, "missing conversation {}", id.as_i64())
            }
            Self::UnexpectedWakeClosed => formatter.write_str("manager wake channel closed"),
            Self::UnexpectedBlock(msg) => formatter.write_str(msg),
        }
    }
}

impl Error for BoardNotifierTestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Store(err) => Some(err),
            Self::HarnessLayer(err) => Some(err),
            Self::Credentials(err) => Some(err),
            Self::McpAuth(err) => Some(err),
            Self::Comment(err) => Some(err),
            Self::Draft(err) => Some(err),
            Self::Join(err) => Some(err),
            Self::MissingConversation(_)
            | Self::UnexpectedWakeClosed
            | Self::UnexpectedBlock(_) => None,
        }
    }
}

impl From<io::Error> for BoardNotifierTestError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<StoreError> for BoardNotifierTestError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

impl From<HarnessLayerError> for BoardNotifierTestError {
    fn from(err: HarnessLayerError) -> Self {
        Self::HarnessLayer(err)
    }
}

impl From<GuestCredentialsError> for BoardNotifierTestError {
    fn from(err: GuestCredentialsError) -> Self {
        Self::Credentials(err)
    }
}

impl From<McpAuthError> for BoardNotifierTestError {
    fn from(err: McpAuthError) -> Self {
        Self::McpAuth(err)
    }
}

impl From<TaskCommentRejection> for BoardNotifierTestError {
    fn from(err: TaskCommentRejection) -> Self {
        Self::Comment(err)
    }
}

impl From<BoardDraftRejection> for BoardNotifierTestError {
    fn from(err: BoardDraftRejection) -> Self {
        Self::Draft(err)
    }
}

impl From<task::JoinError> for BoardNotifierTestError {
    fn from(err: task::JoinError) -> Self {
        Self::Join(err)
    }
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, BoardNotifierTestError> {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.path)
            && err.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(path = %self.path.display(), %err, "failed to remove test temp dir");
        }
    }
}

struct NotifierFixture {
    dir: TempDirGuard,
    store: Arc<SqliteStore>,
    bus: Arc<ChangeHub>,
    board_notify: Arc<Notify>,
    runner: Arc<ManagerRunner>,
    pool: Arc<ManagerVmPool>,
    credentials: GuestCredentials,
    shutdown: CancellationToken,
    wake_rx: mpsc::UnboundedReceiver<ConversationId>,
    mem_tx: watch::Sender<Option<HostMemorySample>>,
    defer_signal: DeferSignal,
    notifier_task: Option<task::JoinHandle<()>>,
}

impl NotifierFixture {
    async fn new(prefix: &str) -> Result<Self, BoardNotifierTestError> {
        let fixture = Self::new_latched(prefix).await?;
        fixture.runner.unlatch();
        Ok(fixture)
    }

    async fn new_latched(prefix: &str) -> Result<Self, BoardNotifierTestError> {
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
        let signing_key = load_or_create_signing_key(&dir.path)?;
        let mcp_auth = Arc::new(McpTokenBroker::new(
            String::from("http://127.0.0.1:0/mcp"),
            signing_key,
            cred_handle,
        ));
        let (mem_tx, mem_rx) = watch::channel(None);
        let shutdown = CancellationToken::new();
        let schedule_notify = Arc::new(Notify::new());
        let board_notify = Arc::new(Notify::new());
        let pool = Arc::new(ManagerVmPool::new(ManagerVmPoolConfig {
            data_dir: dir.path.clone(),
            toolchain: VmToolchain::with_default_nix(),
            store: Arc::clone(&store),
            harnesses: Arc::clone(&harnesses),
            bus: Arc::clone(&bus),
            agentd: Arc::clone(&agentd),
            mcp_auth: Arc::clone(&mcp_auth),
            memory_samples: mem_rx,
            shutdown: shutdown.clone(),
        }));
        let (runner, wake_rx) = ManagerRunner::new(ManagerRunnerConfig {
            store: Arc::clone(&store),
            harnesses: Arc::clone(&harnesses),
            bus: Arc::clone(&bus),
            agentd: Arc::clone(&agentd),
            manager_vms: Arc::clone(&pool),
            schedule_notify,
            board_notify: Arc::clone(&board_notify),
            shutdown: shutdown.clone(),
        });
        Ok(Self {
            dir,
            store,
            bus,
            board_notify,
            runner,
            pool,
            credentials,
            shutdown,
            wake_rx,
            mem_tx,
            defer_signal,
            notifier_task: None,
        })
    }

    fn spawn_notifier(&mut self) {
        let handle = BoardNotifier::new(BoardNotifierConfig {
            store: Arc::clone(&self.store),
            manager_runner: Arc::clone(&self.runner),
            bus: Arc::clone(&self.bus),
            board_notify: Arc::clone(&self.board_notify),
            shutdown: self.shutdown.clone(),
            debounce: Duration::ZERO,
        })
        .spawn();
        self.notifier_task = Some(handle);
    }

    fn create_project_and_task(
        &self,
        id: &str,
        title: &str,
    ) -> Result<(ProjectId, TaskId), BoardNotifierTestError> {
        let project_id = ProjectId::new(id);
        let root_path = self.dir.path.join(id);
        fs::create_dir_all(&root_path)?;
        let project = self.store.create_project(&NewProject {
            id: project_id.clone(),
            name: id.to_owned(),
            root_path: root_path.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(project.id, project_id);
        let task = self.store.create_task(
            &NewTask {
                project_id: project_id.clone(),
                parent_task_id: None,
                milestone_id: None,
                title: title.to_owned(),
                description: String::new(),
                status: Some(TaskStatus::Recorded),
                track: None,
                task_type: None,
            },
            None,
        )?;
        Ok((project_id, task.id))
    }

    fn post_user_comment(&self, task_id: TaskId, body: &str) -> Result<(), BoardNotifierTestError> {
        let input = NewTaskComment::new(None, BoardAuthor::user(), body.to_owned())?;
        let comment = self.store.create_task_comment(task_id, &input, None)?;
        assert_eq!(comment.task_id, task_id);
        Ok(())
    }

    fn attach_pm_draft(
        &self,
        conv: &Conversation,
        target: DraftTarget,
        title: &str,
        file_path: &str,
    ) -> Result<BoardDraft, BoardNotifierTestError> {
        let input = NewBoardDraft::new(DraftKind::Design, title, file_path, "Project Manager")?
            .with_touched_conversation(conv.id);
        let principal =
            build_pm_principal(conv).ok_or(BoardNotifierTestError::MissingConversation(conv.id))?;
        match target {
            DraftTarget::Task(task_id) => {
                let guard = principal.draft_write_guard();
                Ok(self
                    .store
                    .create_board_draft_guarded(task_id, &input, &guard)?)
            }
            DraftTarget::Milestone(_) => {
                let actor = BoardEventActor::from_author(
                    &BoardAuthor::from_stored(AuthorKind::Agent, String::from("Project Manager")),
                    Some(principal.sub.to_string()),
                );
                Ok(self.store.create_board_draft(target, &input, &actor)?)
            }
        }
    }

    fn post_pm_comment(
        &self,
        conv: &Conversation,
        task_id: TaskId,
        body: &str,
    ) -> Result<(), BoardNotifierTestError> {
        let principal =
            build_pm_principal(conv).ok_or(BoardNotifierTestError::MissingConversation(conv.id))?;
        let guard = principal.task_write_guard(false);
        let input = NewTaskComment::new(
            None,
            BoardAuthor::from_stored(AuthorKind::Agent, String::from("Project Manager")),
            body.to_owned(),
        )?;
        let comment = self
            .store
            .create_task_comment(task_id, &input, Some(&guard))?;
        assert_eq!(comment.task_id, task_id);
        Ok(())
    }

    async fn recv_wake(&mut self) -> Result<ConversationId, BoardNotifierTestError> {
        self.wake_rx
            .recv()
            .await
            .ok_or(BoardNotifierTestError::UnexpectedWakeClosed)
    }

    async fn sync_pass_via_sentinel(
        &mut self,
        sentinel_task: TaskId,
        sentinel_conv: ConversationId,
        note: &str,
    ) -> Result<(), BoardNotifierTestError> {
        self.post_user_comment(sentinel_task, note)?;
        self.bus.push(ChangeSignal::new(ChangeTopic::Board));
        let woken = self.recv_wake().await?;
        assert_eq!(woken, sentinel_conv);
        self.runner.forget_conversation(sentinel_conv);
        Ok(())
    }

    async fn finish(mut self) -> Result<(), BoardNotifierTestError> {
        self.shutdown.cancel();
        if let Some(handle) = self.notifier_task.take() {
            handle.await?;
        }
        self.runner.shutdown().await;
        self.pool.shutdown_all().await;
        self.credentials.shutdown().await;
        drop(self.mem_tx);
        drop(self.defer_signal);
        drop(self.dir);
        Ok(())
    }
}

#[tokio::test]
async fn user_comment_wakes_enabled_pm_and_advances_cursor() -> Result<(), BoardNotifierTestError> {
    let mut fx = NotifierFixture::new("bn-user-comment").await?;
    let (project_id, task_id) = fx.create_project_and_task("proj-1", "Implement notifications")?;
    let conv = fx.store.create_conversation(&project_id)?;
    assert!(conv.board_notifications_enabled);
    let initial_cursor = conv.board_notifications_cursor;

    fx.spawn_notifier();
    fx.post_user_comment(task_id, "Please prioritize this today")?;
    fx.bus.push(ChangeSignal::new(ChangeTopic::Board));

    let woken = fx.recv_wake().await?;
    assert_eq!(woken, conv.id);

    let latest_cursor = fx.store.latest_board_event_cursor(&project_id)?;
    let updated = fx
        .store
        .get_conversation(conv.id)?
        .ok_or(BoardNotifierTestError::MissingConversation(conv.id))?;
    assert_eq!(updated.board_notifications_cursor, latest_cursor);

    let blocks = fx.store.list_blocks(conv.id)?;
    assert_eq!(blocks.len(), 1);
    let BlockPayload::BoardNotification {
        from_cursor,
        to_cursor,
        event_count,
        markdown,
        ..
    } = &blocks[0].payload
    else {
        return Err(BoardNotifierTestError::UnexpectedBlock(
            "expected BoardNotification block",
        ));
    };
    assert_eq!(*from_cursor, initial_cursor);
    assert_eq!(*to_cursor, latest_cursor);
    assert_eq!(*event_count, 1);
    assert!(markdown.starts_with("- [#"));
    assert!(!markdown.contains("### Board update"));
    assert!(markdown.contains("Please prioritize this today"));

    fx.finish().await
}

#[tokio::test]
async fn pm_self_comment_advances_cursor_without_wake_or_block()
-> Result<(), BoardNotifierTestError> {
    let mut fx = NotifierFixture::new("bn-self-comment").await?;
    let (project_id, task_id) = fx.create_project_and_task("proj-self", "Self authored")?;
    let conv = fx.store.create_conversation(&project_id)?;
    let (sentinel_project, sentinel_task) =
        fx.create_project_and_task("proj-sentinel", "Sentinel")?;
    let sentinel_conv = fx.store.create_conversation(&sentinel_project)?;

    fx.spawn_notifier();
    fx.post_pm_comment(&conv, task_id, "PM status update")?;
    let cursor_after_self = fx.store.latest_board_event_cursor(&project_id)?;

    fx.sync_pass_via_sentinel(sentinel_task, sentinel_conv.id, "sync after self")
        .await?;

    let updated = fx
        .store
        .get_conversation(conv.id)?
        .ok_or(BoardNotifierTestError::MissingConversation(conv.id))?;
    assert_eq!(updated.board_notifications_cursor, cursor_after_self);
    assert_eq!(
        fx.store.list_blocks(conv.id)?,
        [] as [beamshift_core::ledger::Block; 0]
    );
    assert!(fx.wake_rx.try_recv().is_err());

    fx.finish().await
}

#[tokio::test]
async fn comment_while_running_is_deferred_until_idle_notification()
-> Result<(), BoardNotifierTestError> {
    let mut fx = NotifierFixture::new("bn-running").await?;
    let (project_id, task_id) = fx.create_project_and_task("proj-run", "Active turn")?;
    let conv = fx.store.create_conversation(&project_id)?;
    let initial_cursor = conv.board_notifications_cursor;
    let (sentinel_project, sentinel_task) =
        fx.create_project_and_task("proj-run-sentinel", "Sentinel")?;
    let sentinel_conv = fx.store.create_conversation(&sentinel_project)?;

    fx.runner.wake(conv.id);
    assert_eq!(fx.recv_wake().await?, conv.id);
    assert!(fx.runner.is_turn_running(conv.id));

    fx.spawn_notifier();
    fx.post_user_comment(task_id, "Posted mid-turn")?;
    fx.sync_pass_via_sentinel(sentinel_task, sentinel_conv.id, "sync mid-turn")
        .await?;

    let still_running = fx
        .store
        .get_conversation(conv.id)?
        .ok_or(BoardNotifierTestError::MissingConversation(conv.id))?;
    assert_eq!(still_running.board_notifications_cursor, initial_cursor);
    assert_eq!(
        fx.store.list_blocks(conv.id)?,
        [] as [beamshift_core::ledger::Block; 0]
    );

    fx.runner.forget_conversation(conv.id);
    assert!(!fx.runner.is_turn_running(conv.id));
    fx.board_notify.notify_one();

    let woken = fx.recv_wake().await?;
    assert_eq!(woken, conv.id);
    let blocks = fx.store.list_blocks(conv.id)?;
    assert_eq!(blocks.len(), 1);
    let BlockPayload::BoardNotification { markdown, .. } = &blocks[0].payload else {
        return Err(BoardNotifierTestError::UnexpectedBlock(
            "expected BoardNotification block after idle",
        ));
    };
    assert!(markdown.contains("Posted mid-turn"));

    fx.finish().await
}

#[tokio::test]
async fn comment_while_stopped_waits_for_user_resume_flush() -> Result<(), BoardNotifierTestError> {
    let mut fx = NotifierFixture::new("bn-stopped").await?;
    let (project_id, task_id) = fx.create_project_and_task("proj-stop", "Stopped thread")?;
    let conv = fx.store.create_conversation(&project_id)?;
    let initial_cursor = conv.board_notifications_cursor;
    let stopped_ids = fx.store.append_blocks(
        conv.id,
        &[NewBlock::visible(BlockPayload::Status {
            kind: StatusKind::Interrupted { detail: None },
        })],
    )?;
    assert_eq!(stopped_ids.len(), 1);
    let (sentinel_project, sentinel_task) =
        fx.create_project_and_task("proj-stop-sentinel", "Sentinel")?;
    let sentinel_conv = fx.store.create_conversation(&sentinel_project)?;

    fx.spawn_notifier();
    fx.post_user_comment(task_id, "Posted while stopped")?;
    fx.sync_pass_via_sentinel(sentinel_task, sentinel_conv.id, "sync stopped")
        .await?;

    let paused = fx
        .store
        .get_conversation(conv.id)?
        .ok_or(BoardNotifierTestError::MissingConversation(conv.id))?;
    assert_eq!(paused.board_notifications_cursor, initial_cursor);
    assert_eq!(fx.store.list_blocks(conv.id)?.len(), 1);
    assert!(fx.wake_rx.try_recv().is_err());

    let resume_ids = fx.store.append_blocks(
        conv.id,
        &[NewBlock::visible(BlockPayload::Text {
            role: Role::User,
            content: String::from("Continue now"),
            queued_from: None,
        })],
    )?;
    assert_eq!(resume_ids.len(), 1);
    let outcome = flush_board_notifications_for_conversation(
        &fx.store,
        &paused,
        false,
        current_unix_millis(),
    )?;
    assert!(matches!(outcome, FlushOutcome::Appended(_)));

    let blocks = fx.store.list_blocks(conv.id)?;
    assert_eq!(blocks.len(), 3);
    let BlockPayload::BoardNotification { markdown, .. } = &blocks[2].payload else {
        return Err(BoardNotifierTestError::UnexpectedBlock(
            "expected BoardNotification block on resume flush",
        ));
    };
    assert!(markdown.contains("Posted while stopped"));

    fx.finish().await
}

#[tokio::test]
async fn disable_suppresses_delivery_and_reenable_snapshots_cursor_without_replay()
-> Result<(), BoardNotifierTestError> {
    let mut fx = NotifierFixture::new("bn-toggle").await?;
    let (project_id, task_id) = fx.create_project_and_task("proj-toggle", "Toggle test")?;
    let conv = fx.store.create_conversation(&project_id)?;
    let (sentinel_project, sentinel_task) =
        fx.create_project_and_task("proj-toggle-sentinel", "Sentinel")?;
    let sentinel_conv = fx.store.create_conversation(&sentinel_project)?;

    let disabled = fx
        .store
        .set_board_notifications_for_project(&project_id, conv.id, false)?
        .ok_or(BoardNotifierTestError::MissingConversation(conv.id))?;
    assert!(!disabled.board_notifications_enabled);

    fx.spawn_notifier();
    fx.post_user_comment(task_id, "Old comment while disabled")?;
    fx.sync_pass_via_sentinel(sentinel_task, sentinel_conv.id, "sync disabled")
        .await?;
    assert_eq!(
        fx.store.list_blocks(conv.id)?,
        [] as [beamshift_core::ledger::Block; 0]
    );

    let reenabled = fx
        .store
        .set_board_notifications_for_project(&project_id, conv.id, true)?
        .ok_or(BoardNotifierTestError::MissingConversation(conv.id))?;
    assert!(reenabled.board_notifications_enabled);
    let cursor_at_reenable = fx.store.latest_board_event_cursor(&project_id)?;
    assert_eq!(reenabled.board_notifications_cursor, cursor_at_reenable);

    fx.board_notify.notify_one();
    fx.sync_pass_via_sentinel(sentinel_task, sentinel_conv.id, "sync after reenable")
        .await?;
    assert_eq!(
        fx.store.list_blocks(conv.id)?,
        [] as [beamshift_core::ledger::Block; 0]
    );

    fx.post_user_comment(task_id, "Fresh comment after re-enable")?;
    fx.bus.push(ChangeSignal::new(ChangeTopic::Board));
    let woken = fx.recv_wake().await?;
    assert_eq!(woken, conv.id);

    let blocks = fx.store.list_blocks(conv.id)?;
    assert_eq!(blocks.len(), 1);
    let BlockPayload::BoardNotification {
        from_cursor,
        markdown,
        ..
    } = &blocks[0].payload
    else {
        return Err(BoardNotifierTestError::UnexpectedBlock(
            "expected BoardNotification block after re-enable",
        ));
    };
    assert_eq!(*from_cursor, cursor_at_reenable);
    assert!(markdown.contains("Fresh comment after re-enable"));
    assert!(!markdown.contains("Old comment while disabled"));

    fx.finish().await
}

#[tokio::test]
async fn burst_over_fifty_events_advances_to_latest_cursor_without_double_delivery()
-> Result<(), BoardNotifierTestError> {
    let fx = NotifierFixture::new("bn-burst-overflow").await?;
    let (project_id, task_id) = fx.create_project_and_task("proj-burst", "Burst task")?;
    let conv = fx.store.create_conversation(&project_id)?;
    let initial_cursor = conv.board_notifications_cursor;

    for idx in 1..=55 {
        fx.post_user_comment(task_id, &format!("Burst comment #{idx}"))?;
    }
    let latest_cursor = fx.store.latest_board_event_cursor(&project_id)?;

    let first_outcome =
        flush_board_notifications_for_conversation(&fx.store, &conv, true, current_unix_millis())?;
    assert!(matches!(first_outcome, FlushOutcome::Appended(_)));

    let refreshed = fx
        .store
        .get_conversation(conv.id)?
        .ok_or(BoardNotifierTestError::MissingConversation(conv.id))?;
    assert_eq!(refreshed.board_notifications_cursor, latest_cursor);

    let second_outcome = flush_board_notifications_for_conversation(
        &fx.store,
        &refreshed,
        true,
        current_unix_millis(),
    )?;
    assert_eq!(second_outcome, FlushOutcome::None);

    let blocks = fx.store.list_blocks(conv.id)?;
    assert_eq!(blocks.len(), 1);
    let BlockPayload::BoardNotification {
        from_cursor,
        to_cursor,
        event_count,
        markdown,
        ..
    } = &blocks[0].payload
    else {
        return Err(BoardNotifierTestError::UnexpectedBlock(
            "expected single BoardNotification block for burst",
        ));
    };
    assert_eq!(*from_cursor, initial_cursor);
    assert_eq!(*to_cursor, latest_cursor);
    assert_eq!(*event_count, 55);
    assert!(markdown.starts_with("- [#"));
    assert!(!markdown.contains("### Board update"));
    assert!(markdown.contains(&format!(
        "5 more board change(s) up to cursor #{latest_cursor}; call board_get_changes(after_cursor:"
    )));

    fx.finish().await
}

#[tokio::test]
async fn background_work_does_not_block_board_notification_wake()
-> Result<(), BoardNotifierTestError> {
    let mut fx = NotifierFixture::new("bn-bg-work").await?;
    let background = Arc::new(FakeBackgroundWork::default());
    fx.runner
        .register_background_work(Arc::clone(&background) as Arc<dyn BackgroundWorkController>);
    let (project_id, task_id) = fx.create_project_and_task("proj-bg", "Background job")?;
    let conv = fx.store.create_conversation(&project_id)?;

    background.set_active(conv.id, true);
    assert!(fx.runner.has_background_work(conv.id));
    assert!(!fx.runner.is_turn_running(conv.id));

    fx.spawn_notifier();
    fx.post_user_comment(task_id, "Update while subagent active")?;
    fx.bus.push(ChangeSignal::new(ChangeTopic::Board));

    let woken = fx.recv_wake().await?;
    assert_eq!(woken, conv.id);
    let blocks = fx.store.list_blocks(conv.id)?;
    assert_eq!(blocks.len(), 1);
    let BlockPayload::BoardNotification { markdown, .. } = &blocks[0].payload else {
        return Err(BoardNotifierTestError::UnexpectedBlock(
            "expected BoardNotification block while background work active",
        ));
    };
    assert!(markdown.contains("Update while subagent active"));

    fx.finish().await
}

#[tokio::test]
async fn latched_runner_skips_board_notification_delivery() -> Result<(), BoardNotifierTestError> {
    let mut fx = NotifierFixture::new_latched("bn-latched").await?;
    let (project_id, task_id) = fx.create_project_and_task("proj-latched", "Latched")?;
    let conv = fx.store.create_conversation(&project_id)?;
    let initial_cursor = conv.board_notifications_cursor;

    let mut notifier = BoardNotifier::new(BoardNotifierConfig {
        store: Arc::clone(&fx.store),
        manager_runner: Arc::clone(&fx.runner),
        bus: Arc::clone(&fx.bus),
        board_notify: Arc::clone(&fx.board_notify),
        shutdown: fx.shutdown.clone(),
        debounce: Duration::ZERO,
    });

    fx.post_user_comment(task_id, "Comment while latched")?;
    notifier.deliver_for_conversation(conv.id).await;

    let still_latched = fx
        .store
        .get_conversation(conv.id)?
        .ok_or(BoardNotifierTestError::MissingConversation(conv.id))?;
    assert_eq!(still_latched.board_notifications_cursor, initial_cursor);
    assert_eq!(
        fx.store.list_blocks(conv.id)?,
        [] as [beamshift_core::ledger::Block; 0]
    );
    assert!(fx.wake_rx.try_recv().is_err());

    fx.runner.unlatch();
    notifier.deliver_for_conversation(conv.id).await;

    assert_eq!(fx.recv_wake().await?, conv.id);
    let updated = fx
        .store
        .get_conversation(conv.id)?
        .ok_or(BoardNotifierTestError::MissingConversation(conv.id))?;
    assert!(updated.board_notifications_cursor > initial_cursor);
    assert_eq!(fx.store.list_blocks(conv.id)?.len(), 1);

    fx.finish().await
}

#[tokio::test]
async fn rejecting_draft_wakes_owning_pm_with_full_feedback_when_board_notifications_disabled()
-> Result<(), BoardNotifierTestError> {
    let mut fx = NotifierFixture::new("bn-draft-reject-disabled").await?;
    let (project_id, task_id) = fx.create_project_and_task("proj-dr-off", "Draft target")?;
    let pm_primary = fx.store.create_conversation(&project_id)?;
    let pm_author = fx.store.create_conversation(&project_id)?;
    assert!(pm_primary.board_notifications_enabled);
    assert!(!pm_author.board_notifications_enabled);
    let author_initial_cursor = pm_author.board_notifications_cursor;

    let draft = fx.attach_pm_draft(
        &pm_author,
        DraftTarget::Task(task_id),
        "Checkout redesign",
        "design/checkout.html",
    )?;

    let full_feedback = format!(
        "Needs major contrast improvements across every card header and responsive mobile rules.\n\nSecond paragraph detail: {}",
        "x".repeat(160)
    );
    let rejected = fx.store.decide_board_draft(
        draft.id,
        &DraftDecision::new(DraftDecisionAction::Reject, &full_feedback)?,
    )?;
    assert_eq!(rejected.feedback, full_feedback);

    fx.spawn_notifier();
    fx.bus.push(ChangeSignal::new(ChangeTopic::Board));

    let first_woken = fx.recv_wake().await?;
    let second_woken = fx.recv_wake().await?;
    let mut woken_ids = vec![first_woken, second_woken];
    woken_ids.sort();
    assert_eq!(woken_ids, vec![pm_primary.id, pm_author.id]);

    let author_blocks = fx.store.list_blocks(pm_author.id)?;
    assert_eq!(author_blocks.len(), 1);
    let BlockPayload::BoardNotification {
        event_count,
        markdown,
        ..
    } = &author_blocks[0].payload
    else {
        return Err(BoardNotifierTestError::UnexpectedBlock(
            "expected BoardNotification block on owning PM",
        ));
    };
    assert_eq!(*event_count, 1);
    assert!(markdown.contains(&format!("Draft #{}", draft.id)));
    assert!(markdown.contains("Checkout redesign"));
    assert!(markdown.contains(&task_id.display_key()));
    assert!(markdown.contains("design/checkout.html"));
    assert!(markdown.contains(&"x".repeat(160)));
    assert!(markdown.contains("Needs major contrast improvements"));

    let refreshed_author = fx
        .store
        .get_conversation(pm_author.id)?
        .ok_or(BoardNotifierTestError::MissingConversation(pm_author.id))?;
    assert_eq!(
        refreshed_author.board_notifications_cursor,
        author_initial_cursor
    );
    assert_eq!(
        fx.store
            .list_pending_draft_rejections_for_conversation(pm_author.id)?,
        [] as [beamshift_core::board_draft::PendingDraftRejection; 0]
    );

    let primary_blocks = fx.store.list_blocks(pm_primary.id)?;
    assert_eq!(primary_blocks.len(), 1);
    let BlockPayload::BoardNotification {
        markdown: primary_markdown,
        ..
    } = &primary_blocks[0].payload
    else {
        return Err(BoardNotifierTestError::UnexpectedBlock(
            "expected BoardNotification block on enabled primary PM",
        ));
    };
    assert!(primary_markdown.contains("Marked draft"));

    fx.finish().await
}

#[tokio::test]
async fn rejecting_draft_for_enabled_pm_emits_single_deduplicated_notification_with_full_feedback()
-> Result<(), BoardNotifierTestError> {
    let fx = NotifierFixture::new("bn-draft-reject-enabled").await?;
    let (project_id, task_id) = fx.create_project_and_task("proj-dr-on", "Enabled PM draft")?;
    let milestone = fx.store.create_milestone(
        &NewMilestone {
            project_id: project_id.clone(),
            title: String::from("M1"),
            description: String::new(),
        },
        &BoardEventActor::user(),
    )?;
    let pm = fx.store.create_conversation(&project_id)?;
    assert!(pm.board_notifications_enabled);

    let task_draft = fx.attach_pm_draft(
        &pm,
        DraftTarget::Task(task_id),
        "Hero section",
        "design/hero.html",
    )?;
    let milestone_draft = fx.attach_pm_draft(
        &pm,
        DraftTarget::Milestone(milestone.id),
        "Release architecture",
        "docs/arch.md",
    )?;

    fx.post_user_comment(task_id, "Also tighten spacing in footer")?;
    let task_feedback = format!("Hero feedback detail: {}", "y".repeat(150));
    let milestone_feedback = format!("Milestone feedback detail: {}", "z".repeat(150));
    let rejected_task = fx.store.decide_board_draft(
        task_draft.id,
        &DraftDecision::new(DraftDecisionAction::Reject, &task_feedback)?,
    )?;
    assert_eq!(rejected_task.feedback, task_feedback);
    let rejected_milestone = fx.store.decide_board_draft(
        milestone_draft.id,
        &DraftDecision::new(DraftDecisionAction::Reject, &milestone_feedback)?,
    )?;
    assert_eq!(rejected_milestone.feedback, milestone_feedback);

    let first_outcome =
        flush_board_notifications_for_conversation(&fx.store, &pm, true, current_unix_millis())?;
    assert!(matches!(first_outcome, FlushOutcome::Appended(_)));

    let refreshed = fx
        .store
        .get_conversation(pm.id)?
        .ok_or(BoardNotifierTestError::MissingConversation(pm.id))?;
    assert_eq!(
        refreshed.board_notifications_cursor,
        fx.store.latest_board_event_cursor(&project_id)?
    );
    assert_eq!(
        fx.store
            .list_pending_draft_rejections_for_conversation(pm.id)?,
        [] as [beamshift_core::board_draft::PendingDraftRejection; 0]
    );
    assert_eq!(
        flush_board_notifications_for_conversation(
            &fx.store,
            &refreshed,
            true,
            current_unix_millis()
        )?,
        FlushOutcome::None
    );

    let blocks = fx.store.list_blocks(pm.id)?;
    assert_eq!(blocks.len(), 1);
    let BlockPayload::BoardNotification {
        event_count,
        markdown,
        ..
    } = &blocks[0].payload
    else {
        return Err(BoardNotifierTestError::UnexpectedBlock(
            "expected single deduplicated BoardNotification block",
        ));
    };
    assert_eq!(*event_count, 3);
    assert!(markdown.contains("Also tighten spacing in footer"));
    assert!(markdown.contains(&format!("Draft #{}", task_draft.id)));
    assert!(markdown.contains(&task_id.display_key()));
    assert!(markdown.contains("design/hero.html"));
    assert!(markdown.contains(&task_feedback));
    assert!(markdown.contains(&format!("Draft #{}", milestone_draft.id)));
    assert!(markdown.contains(&milestone.id.display_key()));
    assert!(markdown.contains("docs/arch.md"));
    assert!(markdown.contains(&milestone_feedback));
    assert!(!markdown.contains("Marked draft"));

    fx.finish().await
}

#[tokio::test]
async fn draft_rejection_during_active_turn_is_deferred_until_idle_when_disabled()
-> Result<(), BoardNotifierTestError> {
    let mut fx = NotifierFixture::new("bn-draft-reject-busy").await?;
    let (project_id, task_id) = fx.create_project_and_task("proj-dr-busy", "Busy PM")?;
    let first_pm = fx.store.create_conversation(&project_id)?;
    assert!(first_pm.board_notifications_enabled);
    let pm = fx.store.create_conversation(&project_id)?;
    assert!(!pm.board_notifications_enabled);
    let (sentinel_project, sentinel_task) =
        fx.create_project_and_task("proj-dr-busy-sentinel", "Sentinel")?;
    let sentinel_conv = fx.store.create_conversation(&sentinel_project)?;

    let draft = fx.attach_pm_draft(
        &pm,
        DraftTarget::Task(task_id),
        "Mid-turn draft",
        "mid.html",
    )?;

    fx.runner.wake(pm.id);
    assert_eq!(fx.recv_wake().await?, pm.id);
    assert!(fx.runner.is_turn_running(pm.id));

    fx.spawn_notifier();
    let feedback = "Please revise layout spacing after this turn completes.";
    let rejected = fx.store.decide_board_draft(
        draft.id,
        &DraftDecision::new(DraftDecisionAction::Reject, feedback)?,
    )?;
    assert_eq!(rejected.feedback, feedback);

    fx.post_user_comment(sentinel_task, "sync mid-turn draft")?;
    fx.bus.push(ChangeSignal::new(ChangeTopic::Board));
    let mut saw_sentinel = false;
    while !saw_sentinel {
        let woken = fx.recv_wake().await?;
        assert_ne!(woken, pm.id);
        if woken == sentinel_conv.id {
            saw_sentinel = true;
            fx.runner.forget_conversation(sentinel_conv.id);
        } else {
            fx.runner.forget_conversation(woken);
        }
    }
    assert_eq!(
        fx.store.list_blocks(pm.id)?,
        [] as [beamshift_core::ledger::Block; 0]
    );
    assert_eq!(
        fx.store
            .list_pending_draft_rejections_for_conversation(pm.id)?
            .len(),
        1
    );

    fx.runner.forget_conversation(pm.id);
    assert!(!fx.runner.is_turn_running(pm.id));
    fx.board_notify.notify_one();

    let woken = fx.recv_wake().await?;
    assert_eq!(woken, pm.id);
    let blocks = fx.store.list_blocks(pm.id)?;
    assert_eq!(blocks.len(), 1);
    let BlockPayload::BoardNotification { markdown, .. } = &blocks[0].payload else {
        return Err(BoardNotifierTestError::UnexpectedBlock(
            "expected BoardNotification block after active turn ends",
        ));
    };
    assert!(markdown.contains(feedback));

    fx.finish().await
}

#[tokio::test]
async fn draft_rejection_while_stopped_waits_for_resume_flush_even_when_disabled()
-> Result<(), BoardNotifierTestError> {
    let mut fx = NotifierFixture::new("bn-draft-reject-stopped").await?;
    let (project_id, task_id) = fx.create_project_and_task("proj-dr-stop", "Stopped PM")?;
    let first_pm = fx.store.create_conversation(&project_id)?;
    let disabled_first =
        fx.store
            .set_board_notifications_for_project(&project_id, first_pm.id, false)?;
    assert!(disabled_first.is_some());
    let pm = fx.store.create_conversation(&project_id)?;
    assert!(!pm.board_notifications_enabled);

    let stopped_ids = fx.store.append_blocks(
        pm.id,
        &[NewBlock::visible(BlockPayload::Status {
            kind: StatusKind::Interrupted { detail: None },
        })],
    )?;
    assert_eq!(stopped_ids.len(), 1);

    let (sentinel_project, sentinel_task) =
        fx.create_project_and_task("proj-dr-stop-sentinel", "Sentinel")?;
    let sentinel_conv = fx.store.create_conversation(&sentinel_project)?;

    let draft = fx.attach_pm_draft(
        &pm,
        DraftTarget::Task(task_id),
        "Stopped draft",
        "stopped.html",
    )?;
    fx.spawn_notifier();
    let feedback = "Do not wake while stopped; deliver on resume.";
    let rejected = fx.store.decide_board_draft(
        draft.id,
        &DraftDecision::new(DraftDecisionAction::Reject, feedback)?,
    )?;
    assert_eq!(rejected.feedback, feedback);

    fx.sync_pass_via_sentinel(sentinel_task, sentinel_conv.id, "sync stopped draft")
        .await?;
    assert_eq!(fx.store.list_blocks(pm.id)?.len(), 1);
    assert_eq!(
        fx.store
            .list_pending_draft_rejections_for_conversation(pm.id)?
            .len(),
        1
    );
    assert!(fx.wake_rx.try_recv().is_err());

    let resume_ids = fx.store.append_blocks(
        pm.id,
        &[NewBlock::visible(BlockPayload::Text {
            role: Role::User,
            content: String::from("Resume work"),
            queued_from: None,
        })],
    )?;
    assert_eq!(resume_ids.len(), 1);
    let outcome =
        flush_board_notifications_for_conversation(&fx.store, &pm, false, current_unix_millis())?;
    assert!(matches!(outcome, FlushOutcome::Appended(_)));

    let blocks = fx.store.list_blocks(pm.id)?;
    assert_eq!(blocks.len(), 3);
    let BlockPayload::BoardNotification { markdown, .. } = &blocks[2].payload else {
        return Err(BoardNotifierTestError::UnexpectedBlock(
            "expected BoardNotification block on resumed flush",
        ));
    };
    assert!(markdown.contains(feedback));
    assert_eq!(
        fx.store
            .list_pending_draft_rejections_for_conversation(pm.id)?,
        [] as [beamshift_core::board_draft::PendingDraftRejection; 0]
    );

    fx.finish().await
}

#[tokio::test]
async fn approve_dismiss_and_unowned_draft_rejections_do_not_notify_disabled_pm()
-> Result<(), BoardNotifierTestError> {
    let mut fx = NotifierFixture::new("bn-draft-no-notify").await?;
    let (project_id, task_id) = fx.create_project_and_task("proj-dr-none", "No notify")?;
    let first_pm = fx.store.create_conversation(&project_id)?;
    let disabled_first =
        fx.store
            .set_board_notifications_for_project(&project_id, first_pm.id, false)?;
    assert!(disabled_first.is_some());
    let pm = fx.store.create_conversation(&project_id)?;
    assert!(!pm.board_notifications_enabled);

    let (sentinel_project, sentinel_task) =
        fx.create_project_and_task("proj-dr-none-sentinel", "Sentinel")?;
    let sentinel_conv = fx.store.create_conversation(&sentinel_project)?;

    let approved_draft =
        fx.attach_pm_draft(&pm, DraftTarget::Task(task_id), "Approved draft", "ok.html")?;
    let dismissed_draft = fx.attach_pm_draft(
        &pm,
        DraftTarget::Task(task_id),
        "Dismissed draft",
        "skip.html",
    )?;
    let user_draft = fx.store.create_board_draft(
        DraftTarget::Task(task_id),
        &NewBoardDraft::new(DraftKind::Design, "User draft", "user.html", "User")?,
        &BoardEventActor::user(),
    )?;

    let decided_approve = fx.store.decide_board_draft(
        approved_draft.id,
        &DraftDecision::new(DraftDecisionAction::Approve, "")?,
    )?;
    assert_eq!(decided_approve.id, approved_draft.id);
    let decided_dismiss = fx.store.decide_board_draft(
        dismissed_draft.id,
        &DraftDecision::new(DraftDecisionAction::Dismiss, "")?,
    )?;
    assert_eq!(decided_dismiss.id, dismissed_draft.id);
    let decided_user = fx.store.decide_board_draft(
        user_draft.id,
        &DraftDecision::new(DraftDecisionAction::Reject, "Rejected UI draft")?,
    )?;
    assert_eq!(decided_user.id, user_draft.id);

    fx.spawn_notifier();
    fx.sync_pass_via_sentinel(sentinel_task, sentinel_conv.id, "sync non-notifying drafts")
        .await?;

    assert_eq!(
        fx.store.list_blocks(pm.id)?,
        [] as [beamshift_core::ledger::Block; 0]
    );
    assert!(fx.wake_rx.try_recv().is_err());

    fx.finish().await
}

#[tokio::test]
async fn rerejecting_draft_after_delivery_notifies_pm_again_with_updated_feedback()
-> Result<(), BoardNotifierTestError> {
    let mut fx = NotifierFixture::new("bn-draft-rereject").await?;
    let (project_id, task_id) = fx.create_project_and_task("proj-dr-re", "Re-reject draft")?;
    let first_pm = fx.store.create_conversation(&project_id)?;
    let disabled_first =
        fx.store
            .set_board_notifications_for_project(&project_id, first_pm.id, false)?;
    assert!(disabled_first.is_some());
    let pm = fx.store.create_conversation(&project_id)?;
    assert!(!pm.board_notifications_enabled);

    let draft = fx.attach_pm_draft(
        &pm,
        DraftTarget::Task(task_id),
        "Iterative draft",
        "iter.html",
    )?;
    fx.spawn_notifier();

    let first_feedback = "Round one feedback: fix header alignment.";
    let rejected_one = fx.store.decide_board_draft(
        draft.id,
        &DraftDecision::new(DraftDecisionAction::Reject, first_feedback)?,
    )?;
    assert_eq!(rejected_one.feedback, first_feedback);
    fx.bus.push(ChangeSignal::new(ChangeTopic::Board));
    assert_eq!(fx.recv_wake().await?, pm.id);
    fx.runner.forget_conversation(pm.id);

    let second_feedback = "Round two feedback: update color tokens too.";
    let rejected_two = fx.store.decide_board_draft(
        draft.id,
        &DraftDecision::new(DraftDecisionAction::Reject, second_feedback)?,
    )?;
    assert_eq!(rejected_two.feedback, second_feedback);
    fx.bus.push(ChangeSignal::new(ChangeTopic::Board));
    assert_eq!(fx.recv_wake().await?, pm.id);

    let blocks = fx.store.list_blocks(pm.id)?;
    assert_eq!(blocks.len(), 2);
    let BlockPayload::BoardNotification {
        markdown: first_md, ..
    } = &blocks[0].payload
    else {
        return Err(BoardNotifierTestError::UnexpectedBlock(
            "expected first rejection notification block",
        ));
    };
    let BlockPayload::BoardNotification {
        markdown: second_md,
        ..
    } = &blocks[1].payload
    else {
        return Err(BoardNotifierTestError::UnexpectedBlock(
            "expected second rejection notification block",
        ));
    };
    assert!(first_md.contains(first_feedback));
    assert!(second_md.contains(second_feedback));
    assert!(!second_md.contains(first_feedback));

    fx.finish().await
}

#[tokio::test]
async fn rejected_draft_beyond_page_limit_keeps_accurate_remaining_count_and_delivers_full_feedback()
-> Result<(), BoardNotifierTestError> {
    let fx = NotifierFixture::new("bn-draft-reject-beyond-limit").await?;
    let (project_id, task_id) = fx.create_project_and_task("proj-dr-limit", "Burst draft")?;
    let pm = fx.store.create_conversation(&project_id)?;
    assert!(pm.board_notifications_enabled);
    let initial_cursor = pm.board_notifications_cursor;

    let draft = fx.attach_pm_draft(
        &pm,
        DraftTarget::Task(task_id),
        "Overflow draft",
        "overflow.html",
    )?;
    for idx in 1..=52 {
        fx.post_user_comment(task_id, &format!("Burst note #{idx}"))?;
    }
    let long_feedback = format!("Full overflow rejection detail: {}", "q".repeat(140));
    let rejected = fx.store.decide_board_draft(
        draft.id,
        &DraftDecision::new(DraftDecisionAction::Reject, &long_feedback)?,
    )?;
    assert_eq!(rejected.feedback, long_feedback);
    let latest_cursor = fx.store.latest_board_event_cursor(&project_id)?;

    let outcome =
        flush_board_notifications_for_conversation(&fx.store, &pm, true, current_unix_millis())?;
    assert!(matches!(outcome, FlushOutcome::Appended(_)));

    let refreshed = fx
        .store
        .get_conversation(pm.id)?
        .ok_or(BoardNotifierTestError::MissingConversation(pm.id))?;
    assert_eq!(refreshed.board_notifications_cursor, latest_cursor);
    assert_eq!(
        fx.store
            .list_pending_draft_rejections_for_conversation(pm.id)?,
        [] as [beamshift_core::board_draft::PendingDraftRejection; 0]
    );

    let blocks = fx.store.list_blocks(pm.id)?;
    assert_eq!(blocks.len(), 1);
    let BlockPayload::BoardNotification {
        from_cursor,
        to_cursor,
        event_count,
        markdown,
        ..
    } = &blocks[0].payload
    else {
        return Err(BoardNotifierTestError::UnexpectedBlock(
            "expected BoardNotification block for overflow draft rejection",
        ));
    };
    assert_eq!(*from_cursor, initial_cursor);
    assert_eq!(*to_cursor, latest_cursor);
    assert_eq!(*event_count, 53);
    assert!(markdown.contains(&format!("Draft #{}", draft.id)));
    assert!(markdown.contains(&long_feedback));
    assert!(markdown.contains(&format!(
        "_3 more board change(s) up to cursor #{latest_cursor}; call board_get_changes(after_cursor:"
    )));

    fx.finish().await
}

#[tokio::test]
async fn filtered_empty_board_page_with_pending_rejection_delivers_rejection_and_advances_cursor()
-> Result<(), BoardNotifierTestError> {
    let fx = NotifierFixture::new("bn-draft-reject-filtered-empty").await?;
    let (project_id, task_id) = fx.create_project_and_task("proj-dr-filt", "Filtered empty")?;
    let pm = fx.store.create_conversation(&project_id)?;
    let disabled = fx
        .store
        .set_board_notifications_for_project(&project_id, pm.id, false)?
        .ok_or(BoardNotifierTestError::MissingConversation(pm.id))?;
    assert!(!disabled.board_notifications_enabled);

    let draft = fx.attach_pm_draft(
        &disabled,
        DraftTarget::Task(task_id),
        "Filtered empty draft",
        "filt.html",
    )?;
    let feedback = "Keep delivering even when subsequent events are self-authored.";
    let rejected = fx.store.decide_board_draft(
        draft.id,
        &DraftDecision::new(DraftDecisionAction::Reject, feedback)?,
    )?;
    assert_eq!(rejected.feedback, feedback);
    let rejection_seq = fx
        .store
        .list_pending_draft_rejections_for_conversation(pm.id)?[0]
        .event_seq;

    let reenabled = fx
        .store
        .set_board_notifications_for_project(&project_id, pm.id, true)?
        .ok_or(BoardNotifierTestError::MissingConversation(pm.id))?;
    assert!(reenabled.board_notifications_enabled);
    assert_eq!(reenabled.board_notifications_cursor, rejection_seq);

    fx.post_pm_comment(&reenabled, task_id, "Self-authored PM update")?;
    let self_event_cursor = fx.store.latest_board_event_cursor(&project_id)?;
    assert!(self_event_cursor > rejection_seq);

    let outcome = flush_board_notifications_for_conversation(
        &fx.store,
        &reenabled,
        true,
        current_unix_millis(),
    )?;
    assert!(matches!(outcome, FlushOutcome::Appended(_)));

    let refreshed = fx
        .store
        .get_conversation(pm.id)?
        .ok_or(BoardNotifierTestError::MissingConversation(pm.id))?;
    assert_eq!(refreshed.board_notifications_cursor, self_event_cursor);
    assert_eq!(
        fx.store
            .list_pending_draft_rejections_for_conversation(pm.id)?,
        [] as [beamshift_core::board_draft::PendingDraftRejection; 0]
    );

    let blocks = fx.store.list_blocks(pm.id)?;
    assert_eq!(blocks.len(), 1);
    let BlockPayload::BoardNotification {
        from_cursor,
        to_cursor,
        event_count,
        markdown,
        ..
    } = &blocks[0].payload
    else {
        return Err(BoardNotifierTestError::UnexpectedBlock(
            "expected BoardNotification block on filtered-empty page with pending rejection",
        ));
    };
    assert_eq!(*from_cursor, rejection_seq - 1);
    assert_eq!(*to_cursor, self_event_cursor);
    assert_eq!(*event_count, 1);
    assert!(markdown.contains(feedback));
    assert!(!markdown.contains("Self-authored PM update"));

    fx.finish().await
}

#[tokio::test]
async fn pre_cursor_pending_rejection_with_newer_board_changes_expands_from_cursor_range()
-> Result<(), BoardNotifierTestError> {
    let fx = NotifierFixture::new("bn-draft-reject-pre-cursor").await?;
    let (project_id, task_id) = fx.create_project_and_task("proj-dr-pre", "Pre-cursor draft")?;
    let pm = fx.store.create_conversation(&project_id)?;
    let disabled = fx
        .store
        .set_board_notifications_for_project(&project_id, pm.id, false)?
        .ok_or(BoardNotifierTestError::MissingConversation(pm.id))?;

    let draft = fx.attach_pm_draft(
        &disabled,
        DraftTarget::Task(task_id),
        "Earlier draft",
        "earlier.html",
    )?;
    let feedback = "Earlier rejection predating re-enabled cursor.";
    let rejected = fx.store.decide_board_draft(
        draft.id,
        &DraftDecision::new(DraftDecisionAction::Reject, feedback)?,
    )?;
    assert_eq!(rejected.feedback, feedback);
    let rejection_seq = fx
        .store
        .list_pending_draft_rejections_for_conversation(pm.id)?[0]
        .event_seq;

    fx.post_user_comment(task_id, "Comment before re-enable")?;
    let reenabled = fx
        .store
        .set_board_notifications_for_project(&project_id, pm.id, true)?
        .ok_or(BoardNotifierTestError::MissingConversation(pm.id))?;
    assert!(reenabled.board_notifications_cursor > rejection_seq);

    fx.post_user_comment(task_id, "Comment after re-enable")?;
    let latest_cursor = fx.store.latest_board_event_cursor(&project_id)?;

    let outcome = flush_board_notifications_for_conversation(
        &fx.store,
        &reenabled,
        true,
        current_unix_millis(),
    )?;
    assert!(matches!(outcome, FlushOutcome::Appended(_)));

    let refreshed = fx
        .store
        .get_conversation(pm.id)?
        .ok_or(BoardNotifierTestError::MissingConversation(pm.id))?;
    assert_eq!(refreshed.board_notifications_cursor, latest_cursor);
    assert_eq!(
        fx.store
            .list_pending_draft_rejections_for_conversation(pm.id)?,
        [] as [beamshift_core::board_draft::PendingDraftRejection; 0]
    );

    let blocks = fx.store.list_blocks(pm.id)?;
    assert_eq!(blocks.len(), 1);
    let BlockPayload::BoardNotification {
        from_cursor,
        to_cursor,
        event_count,
        markdown,
        ..
    } = &blocks[0].payload
    else {
        return Err(BoardNotifierTestError::UnexpectedBlock(
            "expected BoardNotification block covering pre-cursor rejection and newer comment",
        ));
    };
    assert_eq!(*from_cursor, rejection_seq - 1);
    assert_eq!(*to_cursor, latest_cursor);
    assert_eq!(*event_count, 2);
    assert!(markdown.contains(feedback));
    assert!(markdown.contains("Comment after re-enable"));
    assert!(!markdown.contains("Comment before re-enable"));

    fx.finish().await
}

#[tokio::test]
async fn stopped_conversation_caches_block_tail_and_invalidates_on_resume()
-> Result<(), BoardNotifierTestError> {
    let mut fx = NotifierFixture::new("bn-stopped-cache").await?;
    let (project_id, task_id) = fx.create_project_and_task("proj-stop-cache", "Stopped cache")?;
    let first_pm = fx.store.create_conversation(&project_id)?;
    let disabled_first =
        fx.store
            .set_board_notifications_for_project(&project_id, first_pm.id, false)?;
    assert!(disabled_first.is_some());
    let pm = fx.store.create_conversation(&project_id)?;
    assert!(!pm.board_notifications_enabled);

    let interrupt_ids = fx.store.append_blocks(
        pm.id,
        &[NewBlock::visible(BlockPayload::Status {
            kind: StatusKind::Interrupted { detail: None },
        })],
    )?;
    assert_eq!(interrupt_ids.len(), 1);

    let draft = fx.attach_pm_draft(
        &pm,
        DraftTarget::Task(task_id),
        "Cached stop draft",
        "stop-cache.html",
    )?;
    let feedback = "Deliver after user resumes stopped manager.";
    let rejected = fx.store.decide_board_draft(
        draft.id,
        &DraftDecision::new(DraftDecisionAction::Reject, feedback)?,
    )?;
    assert_eq!(rejected.feedback, feedback);

    let mut notifier = BoardNotifier::new(BoardNotifierConfig {
        store: Arc::clone(&fx.store),
        manager_runner: Arc::clone(&fx.runner),
        bus: Arc::clone(&fx.bus),
        board_notify: Arc::clone(&fx.board_notify),
        shutdown: fx.shutdown.clone(),
        debounce: Duration::ZERO,
    });

    notifier.deliver_pending().await;
    assert_eq!(
        notifier.stopped_at_block.get(&pm.id).copied(),
        Some(Some(interrupt_ids[0]))
    );
    assert_eq!(fx.store.list_blocks(pm.id)?.len(), 1);
    assert!(fx.wake_rx.try_recv().is_err());

    notifier.deliver_pending().await;
    assert_eq!(
        notifier.stopped_at_block.get(&pm.id).copied(),
        Some(Some(interrupt_ids[0]))
    );
    assert_eq!(fx.store.list_blocks(pm.id)?.len(), 1);

    let resume_ids = fx.store.append_blocks(
        pm.id,
        &[NewBlock::visible(BlockPayload::Text {
            role: Role::User,
            content: String::from("Resume now"),
            queued_from: None,
        })],
    )?;
    assert_eq!(resume_ids.len(), 1);

    notifier.deliver_pending().await;
    assert!(!notifier.stopped_at_block.contains_key(&pm.id));
    assert_eq!(fx.recv_wake().await?, pm.id);

    let blocks = fx.store.list_blocks(pm.id)?;
    assert_eq!(blocks.len(), 3);
    let BlockPayload::BoardNotification { markdown, .. } = &blocks[2].payload else {
        return Err(BoardNotifierTestError::UnexpectedBlock(
            "expected BoardNotification block after stopped cache invalidated",
        ));
    };
    assert!(markdown.contains(feedback));

    fx.finish().await
}
