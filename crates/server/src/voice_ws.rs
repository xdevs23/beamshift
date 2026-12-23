// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use beamshift_contracts::{
    DictationInsert, DraftScopeKindWire, VoiceClientMessage, VoiceErrorCode, VoiceServerMessage,
};
use beamshift_core::access::{AccessLinkId, Permission};
use beamshift_core::project::{ProjectId, ProjectStore};
use beamshift_core::server_draft::{
    DraftKey, DraftScopeKind, ServerDraftStore, is_valid_draft_target_id,
};
use beamshift_core::terminal::{TabId, TabKind};
use beamshift_daemon_protocol::client::DaemonClientError;
use beamshift_store::StoreError;
use beamshift_voice::{
    AudioRejected, RecognizerLease, SampleRate, VoiceError, VoicePrepProgress, VoiceSession,
};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use tokio::sync::watch;
use tokio::task;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::api::ApiError;
use crate::auth::AuthenticatedSession;
use crate::routes::ServerContext;
use crate::session_sockets::{
    SessionSocketGuard, SocketPermissionCheck, register_and_verify_socket, wait_until_unix_millis,
};

type VoiceSink = SplitSink<WebSocket, Message>;
type VoiceStream = SplitStream<WebSocket>;

const HANDOFF_FLUSH_TIMEOUT: Duration = Duration::from_millis(750);

#[derive(Debug, Deserialize)]
pub struct DictateQuery {
    pub project_id: String,
    pub scope_kind: DraftScopeKindWire,
    pub target_id: String,
    #[serde(default)]
    pub insert_offset: Option<usize>,
    #[serde(default)]
    pub base_revision: Option<i64>,
}

struct ChatDraftTarget {
    key: DraftKey,
    actor_link_id: AccessLinkId,
    insert: Option<DictationInsert>,
    base_revision: Option<i64>,
}

impl ChatDraftTarget {
    const fn set_cursor(&mut self, utf16_offset: usize) {
        self.insert = Some(DictationInsert::at_utf16(utf16_offset));
        self.base_revision = None;
    }
}

enum VoiceTarget {
    Terminal(TabId),
    ChatDraft(ChatDraftTarget),
}

impl VoiceTarget {
    const fn set_cursor(&mut self, utf16_offset: usize) {
        if let Self::ChatDraft(draft) = self {
            draft.set_cursor(utf16_offset);
        }
    }

    const fn uses_pause_notice(&self) -> bool {
        matches!(self, Self::ChatDraft(_))
    }
}

impl fmt::Display for VoiceTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Terminal(tab_id) => write!(formatter, "tab {tab_id}"),
            Self::ChatDraft(draft) => write!(
                formatter,
                "draft {}:{}:{}",
                draft.key.project_id, draft.key.scope_kind, draft.key.target_id
            ),
        }
    }
}

trait ActiveVoiceSession {
    fn push_audio(&self, samples: Vec<f32>) -> Result<(), AudioRejected>;
    fn stop(&self) -> impl Future<Output = Result<(), VoiceError>>;
    fn next_delta(&mut self) -> impl Future<Output = Option<String>>;
    fn join(self) -> impl Future<Output = Result<(), VoiceError>>;
    fn cancel(self);
}

impl ActiveVoiceSession for VoiceSession {
    fn push_audio(&self, samples: Vec<f32>) -> Result<(), AudioRejected> {
        Self::push_audio(self, samples)
    }

    fn stop(&self) -> impl Future<Output = Result<(), VoiceError>> {
        Self::stop(self)
    }

    fn next_delta(&mut self) -> impl Future<Output = Option<String>> {
        Self::next_delta(self)
    }

    fn join(self) -> impl Future<Output = Result<(), VoiceError>> {
        Self::join(self)
    }

    fn cancel(self) {
        Self::cancel(self);
    }
}

pub async fn upgrade(
    session: AuthenticatedSession,
    upgrade: WebSocketUpgrade,
    Path(tab_id): Path<String>,
    State(context): State<Arc<ServerContext>>,
) -> Response {
    let id = TabId::new(tab_id);
    let tab = match context.daemon.get_tab(&id).await {
        Ok(Some(tab)) => tab,
        Ok(None) => {
            debug!(tab = %id, "voice dictation requested for an unknown tab");
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(error) => {
            warn!(tab = %id, error = &error as &dyn Error, "failed to look up the tab for voice dictation");
            return StatusCode::NOT_FOUND.into_response();
        }
    };
    if session.require_tab_access(&tab).is_err() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let required_check = SocketPermissionCheck::Tab {
        owner: tab.owner,
        is_local_shell: tab.kind == TabKind::Local,
    };
    let socket_guard =
        match register_and_verify_socket(&context, &session, required_check, true).await {
            Ok(guard) => guard,
            Err(rejection) => return rejection.into_response(),
        };
    let expires_at = session.session.effective_expires_at();
    upgrade.on_upgrade(move |socket| {
        serve_voice(
            socket,
            VoiceTarget::Terminal(id),
            expires_at,
            socket_guard,
            context,
        )
    })
}

pub async fn upgrade_dictate(
    session: AuthenticatedSession,
    upgrade: WebSocketUpgrade,
    Query(query): Query<DictateQuery>,
    State(context): State<Arc<ServerContext>>,
) -> Response {
    let scope_kind = match query.scope_kind {
        DraftScopeKindWire::ManagerChat => DraftScopeKind::ManagerChat,
        DraftScopeKindWire::CodingChat => DraftScopeKind::CodingChat,
        DraftScopeKindWire::BoardTask
        | DraftScopeKindWire::BoardComment
        | DraftScopeKindWire::Unknown => {
            return ApiError::bad_request(
                "invalid_scope_kind",
                "Invalid dictation draft scope kind.",
            )
            .into_response();
        }
    };
    if query.project_id.trim().is_empty() {
        return ApiError::bad_request("invalid_project_id", "Project identifier is required.")
            .into_response();
    }
    if !is_valid_draft_target_id(&query.target_id) {
        return ApiError::bad_request("invalid_target_id", "Invalid draft target identifier.")
            .into_response();
    }
    if query.base_revision.is_some_and(|rev| rev < 1) {
        return ApiError::bad_request("invalid_base_revision", "Invalid draft base revision.")
            .into_response();
    }

    let pid = ProjectId::new(query.project_id);
    let required_permission = match scope_kind {
        DraftScopeKind::ManagerChat => Permission::ProjectManagerWrite,
        DraftScopeKind::CodingChat => Permission::ProjectVmUse,
        DraftScopeKind::BoardTask | DraftScopeKind::BoardComment => Permission::ProjectBoardWrite,
    };
    if let Err(error) = session.require_project(required_permission, &pid) {
        return error.into_response();
    }

    let store = Arc::clone(&context.store);
    let pid_for_check = pid.clone();
    let project_exists = match task::spawn_blocking(move || store.get_project(&pid_for_check)).await
    {
        Ok(Ok(project)) => project.is_some(),
        Ok(Err(error)) => return ApiError::from_store(error).into_response(),
        Err(_) => return ApiError::internal("storage task failed").into_response(),
    };
    if !project_exists {
        return ApiError::not_found("project_not_found", "Project not found.").into_response();
    }

    let socket_guard = match register_and_verify_socket(
        &context,
        &session,
        SocketPermissionCheck::Dictate {
            project_id: pid.clone(),
            scope_kind,
        },
        true,
    )
    .await
    {
        Ok(guard) => guard,
        Err(rejection) => return rejection.into_response(),
    };

    let target = VoiceTarget::ChatDraft(ChatDraftTarget {
        key: DraftKey::new(pid, scope_kind, query.target_id),
        actor_link_id: session.session.link_id,
        insert: query.insert_offset.map(DictationInsert::at_utf16),
        base_revision: query.base_revision,
    });
    let expires_at = session.session.effective_expires_at();
    upgrade.on_upgrade(move |socket| serve_voice(socket, target, expires_at, socket_guard, context))
}

async fn serve_voice(
    socket: WebSocket,
    mut target: VoiceTarget,
    expires_at: i64,
    socket_guard: SessionSocketGuard,
    context: Arc<ServerContext>,
) {
    let stop = socket_guard.token().child_token();
    let (mut sink, mut stream) = socket.split();
    let expiry_watcher = async {
        tokio::select! {
            () = stop.cancelled() => {}
            () = wait_until_unix_millis(expires_at) => {
                stop.cancel();
            }
        }
    };
    let (end, ()) = tokio::join!(
        async {
            let outcome = run_dictation(&mut sink, &mut stream, &mut target, &context, &stop).await;
            stop.cancel();
            outcome
        },
        expiry_watcher
    );
    finish_voice_socket(&mut sink, &target, &end).await;
    drop(socket_guard);
}

async fn finish_voice_socket(sink: &mut VoiceSink, target: &VoiceTarget, end: &DictationEnd) {
    match end {
        DictationEnd::Failed(failure) => {
            warn!(%target, error = failure as &dyn Error, "voice dictation failed");
        }
        DictationEnd::SocketFailed(error) => {
            debug!(%target, %error, "voice WebSocket ended");
        }
        DictationEnd::Finished
        | DictationEnd::Cancelled
        | DictationEnd::ClientLeft
        | DictationEnd::ServerShutdown
        | DictationEnd::ServerRestarting => {}
    }
    if !end.can_reach_client() {
        return;
    }
    if let Some(message) = end.farewell(target)
        && let Err(error) = send_voice_message(sink, &message).await
    {
        debug!(%target, %error, "failed to send final voice status");
        return;
    }
    let close_frame = if matches!(end, DictationEnd::ServerRestarting) {
        Some(CloseFrame {
            code: 1012,
            reason: "server restarting".into(),
        })
    } else {
        None
    };
    if let Err(error) = sink.send(Message::Close(close_frame)).await {
        debug!(%target, %error, "failed to close voice WebSocket");
    }
}

async fn run_dictation(
    sink: &mut VoiceSink,
    stream: &mut VoiceStream,
    target: &mut VoiceTarget,
    context: &ServerContext,
    stop: &CancellationToken,
) -> DictationEnd {
    let restart = &context.handoff_notice;
    let started = async {
        let sample_rate = await_start(sink, stream, target, stop, restart).await?;
        let lease = prepare_recognizer(sink, stream, target, context, stop).await?;
        let session = lease.start_session(sample_rate);
        if let Err(end) = send_status(sink, &VoiceServerMessage::Listening).await {
            session.cancel();
            return Err(end);
        }
        Ok(session)
    };
    match started.await {
        Ok(session) => listen(sink, stream, target, context, stop, session).await,
        Err(end) => end,
    }
}

async fn await_start(
    sink: &mut VoiceSink,
    stream: &mut VoiceStream,
    target: &mut VoiceTarget,
    stop: &CancellationToken,
    restart: &CancellationToken,
) -> Result<SampleRate, DictationEnd> {
    loop {
        tokio::select! {
            biased;
            () = restart.cancelled() => return Err(DictationEnd::ServerRestarting),
            () = stop.cancelled() => return Err(DictationEnd::ServerShutdown),
            frame = stream.next() => match read_frame(frame) {
                ClientFrame::Control(VoiceClientMessage::Start {
                    sample_rate,
                    insert_offset,
                }) => {
                    if let Some(offset) = insert_offset {
                        target.set_cursor(offset);
                    }
                    return SampleRate::new(sample_rate).ok_or(DictationEnd::Failed(
                        DictationFailure::UnsupportedSampleRate(sample_rate),
                    ));
                }
                ClientFrame::Control(VoiceClientMessage::Cursor { utf16_offset }) => {
                    target.set_cursor(utf16_offset);
                }
                ClientFrame::Control(VoiceClientMessage::Stop | VoiceClientMessage::Cancel) => {
                    return Err(DictationEnd::Cancelled);
                }
                ClientFrame::Ping(payload) => answer_ping(sink, payload).await?,
                ClientFrame::Audio(_) | ClientFrame::Ignored => {}
                ClientFrame::Closed => return Err(DictationEnd::ClientLeft),
            },
        }
    }
}

async fn prepare_recognizer(
    sink: &mut VoiceSink,
    stream: &mut VoiceStream,
    target: &mut VoiceTarget,
    context: &ServerContext,
    stop: &CancellationToken,
) -> Result<RecognizerLease, DictationEnd> {
    let (progress_sender, mut progress) = watch::channel(None);
    let mut preparing = pin!(context.voice.prepare(&context.shutdown, |update| {
        progress_sender.send_modify(|latest| *latest = Some(update));
    }));
    loop {
        tokio::select! {
            biased;
            () = context.handoff_notice.cancelled() => return Err(DictationEnd::ServerRestarting),
            () = stop.cancelled() => return Err(DictationEnd::ServerShutdown),
            prepared = &mut preparing => {
                return prepared.map_err(|error| DictationEnd::Failed(DictationFailure::Voice(error)));
            }
            Ok(()) = progress.changed() => {
                let latest = *progress.borrow_and_update();
                if let Some(update) = latest {
                    send_status(sink, &progress_message(update)).await?;
                }
            }
            frame = stream.next() => match read_frame(frame) {
                ClientFrame::Control(VoiceClientMessage::Cursor { utf16_offset }) => {
                    target.set_cursor(utf16_offset);
                }
                ClientFrame::Control(VoiceClientMessage::Stop | VoiceClientMessage::Cancel) => {
                    return Err(DictationEnd::Cancelled);
                }
                ClientFrame::Ping(payload) => answer_ping(sink, payload).await?,
                ClientFrame::Control(VoiceClientMessage::Start { .. })
                | ClientFrame::Audio(_)
                | ClientFrame::Ignored => {}
                ClientFrame::Closed => return Err(DictationEnd::ClientLeft),
            },
        }
    }
}

async fn listen<S: ActiveVoiceSession>(
    sink: &mut VoiceSink,
    stream: &mut VoiceStream,
    target: &mut VoiceTarget,
    context: &ServerContext,
    stop: &CancellationToken,
    mut session: S,
) -> DictationEnd {
    loop {
        tokio::select! {
            biased;
            () = context.handoff_notice.cancelled() => {
                return flush_session_for_restart(sink, target, context, stop, session, true).await;
            }
            () = stop.cancelled() => {
                session.cancel();
                return DictationEnd::ServerShutdown;
            }
            delta = session.next_delta() => {
                let Some(text) = delta else {
                    return ended_without_stop(session).await;
                };
                if let Err(end) = deliver_transcript(sink, context, target, text).await {
                    session.cancel();
                    return end;
                }
            }
            frame = stream.next() => match read_frame(frame) {
                ClientFrame::Audio(frame) => {
                    if let Err(failure) = push_pcm(&session, &frame) {
                        session.cancel();
                        return DictationEnd::Failed(failure);
                    }
                }
                ClientFrame::Control(VoiceClientMessage::Cursor { utf16_offset }) => {
                    target.set_cursor(utf16_offset);
                }
                ClientFrame::Control(VoiceClientMessage::Stop) => {
                    return finish_dictation(sink, stream, target, context, stop, session).await;
                }
                ClientFrame::Control(VoiceClientMessage::Cancel) => {
                    session.cancel();
                    return DictationEnd::Cancelled;
                }
                ClientFrame::Ping(payload) => {
                    if let Err(end) = answer_ping(sink, payload).await {
                        session.cancel();
                        return end;
                    }
                }
                ClientFrame::Control(VoiceClientMessage::Start { .. }) | ClientFrame::Ignored => {}
                ClientFrame::Closed => {
                    session.cancel();
                    return DictationEnd::ClientLeft;
                }
            },
        }
    }
}

async fn finish_dictation<S: ActiveVoiceSession>(
    sink: &mut VoiceSink,
    stream: &mut VoiceStream,
    target: &mut VoiceTarget,
    context: &ServerContext,
    stop: &CancellationToken,
    mut session: S,
) -> DictationEnd {
    if let Err(error) = session.stop().await {
        return DictationEnd::Failed(DictationFailure::Voice(error));
    }
    loop {
        tokio::select! {
            biased;
            () = context.handoff_notice.cancelled() => {
                return flush_session_for_restart(sink, target, context, stop, session, false).await;
            }
            () = stop.cancelled() => {
                session.cancel();
                return DictationEnd::ServerShutdown;
            }
            delta = session.next_delta() => {
                let Some(text) = delta else {
                    break;
                };
                if let Err(end) = deliver_transcript(sink, context, target, text).await {
                    session.cancel();
                    return end;
                }
            }
            frame = stream.next() => match read_frame(frame) {
                ClientFrame::Control(VoiceClientMessage::Cancel) => {
                    session.cancel();
                    return DictationEnd::Cancelled;
                }
                ClientFrame::Closed => {
                    session.cancel();
                    return DictationEnd::ClientLeft;
                }
                ClientFrame::Ping(payload) => {
                    if let Err(end) = answer_ping(sink, payload).await {
                        session.cancel();
                        return end;
                    }
                }
                ClientFrame::Control(
                    VoiceClientMessage::Start { .. }
                    | VoiceClientMessage::Cursor { .. }
                    | VoiceClientMessage::Stop,
                )
                | ClientFrame::Audio(_)
                | ClientFrame::Ignored => {}
            },
        }
    }
    match session.join().await {
        Ok(()) => DictationEnd::Finished,
        Err(error) => DictationEnd::Failed(DictationFailure::Voice(error)),
    }
}

async fn flush_session_for_restart<S: ActiveVoiceSession>(
    sink: &mut VoiceSink,
    target: &mut VoiceTarget,
    context: &ServerContext,
    stop: &CancellationToken,
    mut session: S,
    request_stop: bool,
) -> DictationEnd {
    if request_stop && let Err(error) = session.stop().await {
        debug!(%target, %error, "voice session ended before restart flush");
        return DictationEnd::ServerRestarting;
    }
    let drained = timeout(HANDOFF_FLUSH_TIMEOUT, async {
        loop {
            tokio::select! {
                biased;
                () = stop.cancelled() => return false,
                delta = session.next_delta() => {
                    let Some(text) = delta else {
                        return true;
                    };
                    if let Err(end) = deliver_transcript(sink, context, target, text).await {
                        debug!(%target, "stopping restart flush after delivery end");
                        drop(end);
                        return false;
                    }
                }
            }
        }
    })
    .await;
    if drained == Ok(true) {
        if let Err(error) = session.join().await {
            debug!(%target, %error, "voice worker exited with error during restart flush");
        }
    } else {
        session.cancel();
    }
    DictationEnd::ServerRestarting
}

async fn ended_without_stop<S: ActiveVoiceSession>(session: S) -> DictationEnd {
    let error = session
        .join()
        .await
        .err()
        .unwrap_or(VoiceError::SessionEnded);
    DictationEnd::Failed(DictationFailure::Voice(error))
}

async fn deliver_transcript(
    sink: &mut VoiceSink,
    context: &ServerContext,
    target: &mut VoiceTarget,
    text: String,
) -> Result<(), DictationEnd> {
    match target {
        VoiceTarget::Terminal(tab_id) => context
            .daemon
            .write_input(tab_id, text.as_bytes())
            .await
            .map_err(|error| DictationEnd::Failed(DictationFailure::TerminalClosed(error))),
        VoiceTarget::ChatDraft(draft) => {
            let store = Arc::clone(&context.store);
            let key = draft.key.clone();
            let insert = draft.insert;
            let base_revision = draft.base_revision;
            let actor_link_id = Some(draft.actor_link_id);
            let outcome = task::spawn_blocking(move || {
                store.splice_draft_dictation(&key, insert, base_revision, &text, actor_link_id)
            })
            .await
            .map_err(|_| DictationEnd::Failed(DictationFailure::DraftTaskFailed))?
            .map_err(|error| match error {
                StoreError::DraftBodyTooLarge => {
                    DictationEnd::Failed(DictationFailure::DraftTooLarge)
                }
                other => DictationEnd::Failed(DictationFailure::DraftSave(other)),
            })?;
            if let Some(updated) = outcome {
                draft.insert = Some(updated.insert);
                draft.base_revision = None;
                send_status(
                    sink,
                    &VoiceServerMessage::DraftUpdated {
                        body: updated.body,
                        revision: updated.revision,
                        caret_utf16: updated.caret_utf16,
                    },
                )
                .await?;
            }
            Ok(())
        }
    }
}

fn push_pcm<S: ActiveVoiceSession>(session: &S, frame: &[u8]) -> Result<(), DictationFailure> {
    let (samples, odd_byte) = frame.as_chunks::<2>();
    if !odd_byte.is_empty() {
        debug!(
            bytes = frame.len(),
            "dropping voice frame with an odd byte count"
        );
        return Ok(());
    }
    let full_scale = -f32::from(i16::MIN);
    let pcm = samples
        .iter()
        .map(|&sample| f32::from(i16::from_le_bytes(sample)) / full_scale)
        .collect();
    match session.push_audio(pcm) {
        Ok(()) => Ok(()),
        Err(AudioRejected::QueueFull) => Err(DictationFailure::RecognizerOverloaded),
        Err(AudioRejected::SessionEnded) => {
            debug!("dropping microphone audio after the dictation session ended");
            Ok(())
        }
    }
}

fn progress_message(progress: VoicePrepProgress) -> VoiceServerMessage {
    match progress {
        VoicePrepProgress::Downloading {
            bytes_done,
            bytes_total,
        } => VoiceServerMessage::Downloading {
            bytes_done,
            bytes_total,
        },
        VoicePrepProgress::Loading => VoiceServerMessage::Loading,
    }
}

enum ClientFrame {
    Control(VoiceClientMessage),
    Audio(Bytes),
    Ping(Bytes),
    Ignored,
    Closed,
}

fn read_frame(frame: Option<Result<Message, axum::Error>>) -> ClientFrame {
    match frame {
        Some(Ok(Message::Text(text))) => match serde_json::from_str(text.as_str()) {
            Ok(message) => ClientFrame::Control(message),
            Err(error) => {
                debug!(%error, "ignoring unrecognized voice client message");
                ClientFrame::Ignored
            }
        },
        Some(Ok(Message::Binary(bytes))) => ClientFrame::Audio(bytes),
        Some(Ok(Message::Ping(payload))) => ClientFrame::Ping(payload),
        Some(Ok(Message::Pong(_))) => ClientFrame::Ignored,
        Some(Ok(Message::Close(_))) | None => ClientFrame::Closed,
        Some(Err(error)) => {
            debug!(%error, "voice WebSocket read failed");
            ClientFrame::Closed
        }
    }
}

async fn answer_ping(sink: &mut VoiceSink, payload: Bytes) -> Result<(), DictationEnd> {
    sink.send(Message::Pong(payload))
        .await
        .map_err(|error| DictationEnd::SocketFailed(VoiceSocketError::Send(error)))
}

async fn send_status(
    sink: &mut VoiceSink,
    message: &VoiceServerMessage,
) -> Result<(), DictationEnd> {
    send_voice_message(sink, message)
        .await
        .map_err(DictationEnd::SocketFailed)
}

async fn send_voice_message(
    sink: &mut VoiceSink,
    message: &VoiceServerMessage,
) -> Result<(), VoiceSocketError> {
    let encoded = serde_json::to_string(message).map_err(VoiceSocketError::Encode)?;
    sink.send(Message::Text(encoded.into()))
        .await
        .map_err(VoiceSocketError::Send)
}

enum DictationEnd {
    Finished,
    Cancelled,
    ClientLeft,
    ServerShutdown,
    ServerRestarting,
    SocketFailed(VoiceSocketError),
    Failed(DictationFailure),
}

impl DictationEnd {
    const fn can_reach_client(&self) -> bool {
        !matches!(self, Self::ClientLeft | Self::SocketFailed(_))
    }

    fn farewell(&self, target: &VoiceTarget) -> Option<VoiceServerMessage> {
        match self {
            Self::Finished => Some(VoiceServerMessage::Done),
            Self::ServerRestarting => {
                if target.uses_pause_notice() {
                    Some(VoiceServerMessage::PausedForRestart)
                } else {
                    Some(VoiceServerMessage::Error {
                        code: VoiceErrorCode::ServerRestarting,
                        message: client_message(VoiceErrorCode::ServerRestarting).to_owned(),
                    })
                }
            }
            Self::Failed(failure) => {
                let (code, message) = failure.client_error();
                Some(VoiceServerMessage::Error {
                    code,
                    message: message.to_owned(),
                })
            }
            Self::Cancelled | Self::ClientLeft | Self::ServerShutdown | Self::SocketFailed(_) => {
                None
            }
        }
    }
}

#[derive(Debug)]
enum DictationFailure {
    UnsupportedSampleRate(u32),
    Voice(VoiceError),
    TerminalClosed(DaemonClientError),
    RecognizerOverloaded,
    DraftTooLarge,
    DraftSave(StoreError),
    DraftTaskFailed,
}

impl DictationFailure {
    const fn client_error(&self) -> (VoiceErrorCode, &'static str) {
        let code = match self {
            Self::UnsupportedSampleRate(_) => VoiceErrorCode::UnsupportedSampleRate,
            Self::Voice(VoiceError::ModelInstall(_) | VoiceError::DownloadInterrupted(_)) => {
                VoiceErrorCode::DownloadFailed
            }
            Self::Voice(VoiceError::ModelCorrupt(_)) => VoiceErrorCode::ModelCorrupt,
            Self::Voice(
                VoiceError::ModelPathNotUtf8 { .. }
                | VoiceError::LoadTask(_)
                | VoiceError::RemoveCorruptModel(_)
                | VoiceError::RecognizerInitFailed
                | VoiceError::VerifyModel(_),
            ) => VoiceErrorCode::ModelLoadFailed,
            Self::Voice(VoiceError::SessionEnded | VoiceError::SessionTask(_)) => {
                VoiceErrorCode::SessionFailed
            }
            Self::TerminalClosed(_) => VoiceErrorCode::TerminalClosed,
            Self::RecognizerOverloaded => VoiceErrorCode::RecognizerOverloaded,
            Self::DraftTooLarge => VoiceErrorCode::DraftTooLarge,
            Self::DraftSave(_) | Self::DraftTaskFailed => VoiceErrorCode::DraftSaveFailed,
        };
        (code, client_message(code))
    }
}

const fn client_message(code: VoiceErrorCode) -> &'static str {
    match code {
        VoiceErrorCode::UnsupportedSampleRate => "Unsupported microphone sample rate",
        VoiceErrorCode::DownloadFailed => "Speech model download failed",
        VoiceErrorCode::ModelCorrupt => {
            "Speech model files were corrupted; try again to re-download"
        }
        VoiceErrorCode::ModelLoadFailed => "Unable to load speech model",
        VoiceErrorCode::TerminalClosed => "Terminal closed",
        VoiceErrorCode::RecognizerOverloaded => "Speech recognizer fell behind",
        VoiceErrorCode::ServerRestarting => "Server is restarting; reconnect to continue dictation",
        VoiceErrorCode::DraftTooLarge => "Draft reached its maximum size",
        VoiceErrorCode::DraftSaveFailed => "Failed to save dictated draft",
        VoiceErrorCode::SessionFailed | VoiceErrorCode::Unknown => "Dictation stopped unexpectedly",
    }
}

impl fmt::Display for DictationFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedSampleRate(hz) => {
                write!(formatter, "unsupported microphone sample rate ({hz} Hz)")
            }
            Self::Voice(_) => formatter.write_str("speech engine failed"),
            Self::TerminalClosed(_) => formatter.write_str("terminal closed"),
            Self::RecognizerOverloaded => {
                formatter.write_str("speech recognizer fell behind the microphone audio")
            }
            Self::DraftTooLarge => formatter.write_str("dictated draft exceeded size limit"),
            Self::DraftSave(_) => formatter.write_str("failed to persist dictated draft"),
            Self::DraftTaskFailed => formatter.write_str("draft dictation storage task failed"),
        }
    }
}

impl Error for DictationFailure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::UnsupportedSampleRate(_)
            | Self::RecognizerOverloaded
            | Self::DraftTooLarge
            | Self::DraftTaskFailed => None,
            Self::Voice(source) => Some(source),
            Self::TerminalClosed(source) => Some(source),
            Self::DraftSave(source) => Some(source),
        }
    }
}

#[derive(Debug)]
enum VoiceSocketError {
    Encode(serde_json::Error),
    Send(axum::Error),
}

impl fmt::Display for VoiceSocketError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Encode(_) => formatter.write_str("failed to encode voice status"),
            Self::Send(_) => formatter.write_str("failed to send voice WebSocket frame"),
        }
    }
}

impl Error for VoiceSocketError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Encode(source) => Some(source),
            Self::Send(source) => Some(source),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::error::Error;
    use std::fs;
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use axum::Router;
    use axum::extract::ws::WebSocketUpgrade;
    use axum::http::StatusCode;
    use axum::routing::get;
    use beamshift_contracts::{
        ChangeTopic as WireTopic, DictationInsert, ServerMessage, VoiceClientMessage,
        VoiceServerMessage,
    };
    use beamshift_core::access::{
        AccessLinkId, AccessStore, AppendPermissionEventSpec, CreateAccessLinkSpec,
        LedgerEventType, Permission, PermissionScope, RoleId, SEEDED_OWNER_ROLE_NAME,
    };
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use beamshift_core::server_draft::{
        DraftKey, DraftScopeKind, ServerDraftQuote, ServerDraftStore, UpsertServerDraft,
    };
    use beamshift_voice::{AudioRejected, VoiceError};
    use futures_util::{SinkExt, StreamExt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
    use tokio::task::JoinHandle;
    use tokio::time::timeout;
    use tokio_tungstenite::tungstenite::Message as WsMessage;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::http::HeaderValue;
    use tokio_util::sync::CancellationToken;

    use super::{
        ActiveVoiceSession, ChatDraftTarget, VoiceTarget, finish_voice_socket, listen, send_status,
    };
    use crate::api::tests::StopVmRouteFixture;
    use crate::change_bridge;
    use crate::routes::build_router;

    struct FakeVoiceSession {
        scripted_on_audio: Mutex<VecDeque<String>>,
        flush_delta: Mutex<Option<String>>,
        deltas_tx: Mutex<Option<UnboundedSender<String>>>,
        deltas_rx: UnboundedReceiver<String>,
    }

    impl FakeVoiceSession {
        fn new(on_audio: Vec<&str>, on_flush: Option<&str>) -> Self {
            let (tx, rx) = unbounded_channel();
            Self {
                scripted_on_audio: Mutex::new(on_audio.into_iter().map(str::to_owned).collect()),
                flush_delta: Mutex::new(on_flush.map(str::to_owned)),
                deltas_tx: Mutex::new(Some(tx)),
                deltas_rx: rx,
            }
        }
    }

    impl ActiveVoiceSession for FakeVoiceSession {
        fn push_audio(&self, _samples: Vec<f32>) -> Result<(), AudioRejected> {
            let next = self
                .scripted_on_audio
                .lock()
                .ok()
                .and_then(|mut queue| queue.pop_front());
            if let Some(delta) = next
                && let Ok(guard) = self.deltas_tx.lock()
                && let Some(tx) = guard.as_ref()
            {
                let _sent = tx.send(delta);
            }
            Ok(())
        }

        fn stop(&self) -> impl std::future::Future<Output = Result<(), VoiceError>> {
            let final_delta = self
                .flush_delta
                .lock()
                .ok()
                .and_then(|mut slot| slot.take());
            if let Ok(mut guard) = self.deltas_tx.lock() {
                if let Some(delta) = final_delta
                    && let Some(tx) = guard.as_ref()
                {
                    let _sent = tx.send(delta);
                }
                let _closed = guard.take();
            }
            std::future::ready(Ok(()))
        }

        async fn next_delta(&mut self) -> Option<String> {
            self.deltas_rx.recv().await
        }

        fn join(self) -> impl std::future::Future<Output = Result<(), VoiceError>> {
            std::future::ready(Ok(()))
        }

        fn cancel(self) {
            if let Ok(mut guard) = self.deltas_tx.lock() {
                let _closed = guard.take();
            }
        }
    }

    struct VoiceTestServer {
        fixture: StopVmRouteFixture,
        addr: SocketAddr,
        shutdown: CancellationToken,
        server_task: JoinHandle<()>,
        change_bridge_task: JoinHandle<()>,
    }

    impl VoiceTestServer {
        async fn start(prefix: &str) -> Result<Self, Box<dyn Error>> {
            let (fixture, tabs_changed) = StopVmRouteFixture::new(prefix).await?;
            let shutdown = CancellationToken::new();

            let committed = fixture.context.store.change_log().consumer();
            let voice_changes = fixture.context.voice.subscribe_model_install_changes();
            let store_for_bridge = Arc::clone(&fixture.context.store);
            let sockets_for_bridge = Arc::clone(&fixture.context.session_sockets);
            let bus_for_bridge = Arc::clone(&fixture.context.bus);
            let bridge_shutdown = shutdown.clone();
            let change_bridge_task = tokio::spawn(async move {
                change_bridge::run(
                    store_for_bridge,
                    committed,
                    tabs_changed,
                    voice_changes,
                    sockets_for_bridge,
                    &bus_for_bridge,
                    bridge_shutdown,
                )
                .await;
            });

            let app = build_router(Arc::clone(&fixture.context));
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let addr = listener.local_addr()?;
            let app_shutdown = shutdown.clone();
            let server_task = tokio::spawn(async move {
                let result = axum::serve(listener, app)
                    .with_graceful_shutdown(async move { app_shutdown.cancelled().await })
                    .await;
                assert!(result.is_ok());
            });

            Ok(Self {
                fixture,
                addr,
                shutdown,
                server_task,
                change_bridge_task,
            })
        }

        fn owner_role_id(&self) -> Result<RoleId, Box<dyn Error>> {
            let owner = self
                .fixture
                .context
                .store
                .get_role_by_name(SEEDED_OWNER_ROLE_NAME)?
                .ok_or("missing owner role")?;
            Ok(owner.id)
        }

        fn create_project(&self, id: &str) -> Result<ProjectId, Box<dyn Error>> {
            let root = self.fixture.dir.path.join(id);
            fs::create_dir_all(&root)?;
            let pid = ProjectId::new(id);
            let created = self.fixture.context.store.create_project(&NewProject {
                id: pid.clone(),
                name: format!("Project {id}"),
                root_path: root.to_string_lossy().into_owned(),
                source_kind: ProjectSourceKind::Local,
                remote_url: None,
            })?;
            assert_eq!(created.id, pid);
            Ok(pid)
        }

        fn grant(
            &self,
            role_id: RoleId,
            permission: Permission,
            scope: PermissionScope,
        ) -> Result<(), Box<dyn Error>> {
            let entry =
                self.fixture
                    .context
                    .store
                    .append_permission_event(&AppendPermissionEventSpec {
                        role_id,
                        scope,
                        permission,
                        event_type: LedgerEventType::Granted,
                        actor_link_id: None,
                    })?;
            assert_eq!(entry.role_id, role_id);
            Ok(())
        }

        async fn redeem_role_cookie(
            &self,
            role_id: RoleId,
        ) -> Result<(AccessLinkId, String), Box<dyn Error>> {
            let (link, secret) =
                self.fixture
                    .context
                    .store
                    .create_access_link(&CreateAccessLinkSpec {
                        role_id,
                        label: Some(String::from("voice-test")),
                        single_use: true,
                        ttl_secs: Some(600),
                        created_by_link_id: None,
                    })?;
            let path = format!("/auth/redeem?token={}", secret.expose_secret());
            let (status, set_cookie) = http_get_status_and_cookie(self.addr, &path, None).await?;
            assert_eq!(status, StatusCode::SEE_OTHER);
            let raw_cookie = set_cookie.ok_or("missing Set-Cookie header")?;
            let cookie = raw_cookie
                .split(';')
                .next()
                .ok_or("empty Set-Cookie")?
                .to_owned();
            Ok((link.id, cookie))
        }

        async fn connect_ws_path(
            &self,
            path: &str,
            cookie: &str,
        ) -> Result<
            tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
            tokio_tungstenite::tungstenite::Error,
        > {
            let mut request = format!("ws://{}{path}", self.addr).into_client_request()?;
            if let Ok(value) = HeaderValue::from_str(cookie) {
                let _prev = request.headers_mut().insert("Cookie", value);
            }
            let (ws, _) = tokio_tungstenite::connect_async(request).await?;
            Ok(ws)
        }

        async fn finish(self) -> Result<(), Box<dyn Error>> {
            self.shutdown.cancel();
            self.server_task.await?;
            self.change_bridge_task.await?;
            self.fixture.shutdown_context().await;
            Ok(())
        }
    }

    async fn http_get_status_and_cookie(
        addr: SocketAddr,
        path: &str,
        cookie: Option<&str>,
    ) -> Result<(StatusCode, Option<String>), Box<dyn Error>> {
        let mut stream = TcpStream::connect(addr).await?;
        let cookie_header = cookie
            .map(|value| format!("Cookie: {value}\r\n"))
            .unwrap_or_default();
        let raw_request = format!(
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{cookie_header}Connection: close\r\n\r\n"
        );
        stream.write_all(raw_request.as_bytes()).await?;
        stream.flush().await?;
        let mut raw = Vec::new();
        let bytes = stream.read_to_end(&mut raw).await?;
        assert!(bytes > 0);
        let text = String::from_utf8(raw)?;
        let (head, _) = text
            .split_once("\r\n\r\n")
            .ok_or("malformed HTTP response")?;
        let mut lines = head.split("\r\n");
        let status_line = lines.next().ok_or("missing status line")?;
        let code: u16 = status_line
            .split_whitespace()
            .nth(1)
            .ok_or("missing status code")?
            .parse()?;
        let mut set_cookie = None;
        for line in lines {
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("set-cookie")
            {
                set_cookie = Some(value.trim().to_owned());
            }
        }
        Ok((StatusCode::from_u16(code)?, set_cookie))
    }

    async fn recv_voice_message(
        ws: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
    ) -> Result<VoiceServerMessage, Box<dyn Error>> {
        timeout(Duration::from_secs(3), async {
            while let Some(frame) = ws.next().await {
                if let WsMessage::Text(text) = frame? {
                    return Ok(serde_json::from_str::<VoiceServerMessage>(text.as_str())?);
                }
            }
            Err("voice WebSocket closed before expected message".into())
        })
        .await?
    }

    async fn recv_server_message(
        ws: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
    ) -> Result<ServerMessage, Box<dyn Error>> {
        timeout(Duration::from_secs(3), async {
            while let Some(frame) = ws.next().await {
                if let WsMessage::Text(text) = frame? {
                    return Ok(serde_json::from_str::<ServerMessage>(text.as_str())?);
                }
            }
            Err("main WebSocket closed before expected message".into())
        })
        .await?
    }

    fn ws_http_error_status(err: &tokio_tungstenite::tungstenite::Error) -> Option<StatusCode> {
        match err {
            tokio_tungstenite::tungstenite::Error::Http(resp) => Some(resp.status()),
            _ => None,
        }
    }

    async fn assert_ws_rejected(
        server: &VoiceTestServer,
        path: &str,
        cookie: &str,
        expected: StatusCode,
    ) -> Result<(), Box<dyn Error>> {
        let err = server
            .connect_ws_path(path, cookie)
            .await
            .err()
            .ok_or("expected WebSocket upgrade rejection")?;
        assert_eq!(ws_http_error_status(&err), Some(expected));
        Ok(())
    }

    #[tokio::test]
    async fn dictate_ws_enforces_scope_rbac_validation_and_handoff_pause()
    -> Result<(), Box<dyn Error>> {
        let server = VoiceTestServer::start("bs-voice-rbac").await?;
        let p1 = server.create_project("proj-a")?;
        let p2 = server.create_project("proj-b")?;

        let mgr_writer = server.fixture.context.store.create_role("Manager Writer")?;
        server.grant(
            mgr_writer.id,
            Permission::ProjectManagerWrite,
            PermissionScope::Project(p1.clone()),
        )?;
        let (_, mgr_cookie) = server.redeem_role_cookie(mgr_writer.id).await?;

        let vm_user = server.fixture.context.store.create_role("VM User")?;
        server.grant(
            vm_user.id,
            Permission::ProjectVmUse,
            PermissionScope::Project(p1.clone()),
        )?;
        let (_, vm_cookie) = server.redeem_role_cookie(vm_user.id).await?;

        let p1_str = p1.as_str();
        let p2_str = p2.as_str();
        for (path, cookie, expected) in [
            (
                String::from("/ws/manager/dictate"),
                mgr_cookie.as_str(),
                StatusCode::BAD_REQUEST,
            ),
            (
                format!(
                    "/ws/manager/dictate?project_id={p1_str}&scope_kind=board_task&target_id=new"
                ),
                mgr_cookie.as_str(),
                StatusCode::BAD_REQUEST,
            ),
            (
                format!(
                    "/ws/manager/dictate?project_id={p1_str}&scope_kind=coding_chat&target_id=new"
                ),
                mgr_cookie.as_str(),
                StatusCode::NOT_FOUND,
            ),
            (
                format!(
                    "/ws/manager/dictate?project_id={p2_str}&scope_kind=manager_chat&target_id=new"
                ),
                mgr_cookie.as_str(),
                StatusCode::NOT_FOUND,
            ),
            (
                format!(
                    "/ws/manager/dictate?project_id={p1_str}&scope_kind=manager_chat&target_id=new"
                ),
                vm_cookie.as_str(),
                StatusCode::NOT_FOUND,
            ),
        ] {
            assert_ws_rejected(&server, &path, cookie, expected).await?;
        }

        let mut mgr_ws = server
            .connect_ws_path(
                &format!(
                    "/ws/manager/dictate?project_id={p1_str}&scope_kind=manager_chat&target_id=new"
                ),
                &mgr_cookie,
            )
            .await?;
        let mut vm_ws = server
            .connect_ws_path(
                &format!(
                    "/ws/manager/dictate?project_id={p1_str}&scope_kind=coding_chat&target_id=42"
                ),
                &vm_cookie,
            )
            .await?;

        server.fixture.context.handoff_notice.cancel();
        assert_eq!(
            recv_voice_message(&mut mgr_ws).await?,
            VoiceServerMessage::PausedForRestart
        );
        assert_eq!(
            recv_voice_message(&mut vm_ws).await?,
            VoiceServerMessage::PausedForRestart
        );

        let close_frame = timeout(Duration::from_secs(3), async {
            while let Some(frame) = mgr_ws.next().await {
                if let WsMessage::Close(close) = frame? {
                    return Ok::<_, Box<dyn Error>>(close);
                }
            }
            Ok(None)
        })
        .await??;
        assert_eq!(close_frame.map(|frame| u16::from(frame.code)), Some(1012));

        server.finish().await
    }

    async fn spawn_fake_dictation_endpoint(
        ctx: Arc<crate::routes::ServerContext>,
        key: DraftKey,
        actor_link_id: AccessLinkId,
        shutdown: CancellationToken,
    ) -> Result<(SocketAddr, JoinHandle<()>), Box<dyn Error>> {
        let fake_route = Router::new().route(
            "/test-dictate",
            get(move |upgrade: WebSocketUpgrade| {
                let ctx = Arc::clone(&ctx);
                let key = key.clone();
                async move {
                    upgrade.on_upgrade(move |socket| async move {
                        let (mut sink, mut stream) = socket.split();
                        let mut target = VoiceTarget::ChatDraft(ChatDraftTarget {
                            key,
                            actor_link_id,
                            insert: Some(DictationInsert::at_utf16(5)),
                            base_revision: Some(1),
                        });
                        let stop = ctx.shutdown.child_token();
                        let session = FakeVoiceSession::new(vec!["world", "Hey"], Some(" there"));
                        assert!(
                            send_status(&mut sink, &VoiceServerMessage::Listening)
                                .await
                                .is_ok()
                        );
                        let end =
                            listen(&mut sink, &mut stream, &mut target, &ctx, &stop, session).await;
                        finish_voice_socket(&mut sink, &target, &end).await;
                    })
                }
            }),
        );
        let fake_listener = TcpListener::bind("127.0.0.1:0").await?;
        let fake_addr = fake_listener.local_addr()?;
        let fake_task = tokio::spawn(async move {
            let result = axum::serve(fake_listener, fake_route)
                .with_graceful_shutdown(async move { shutdown.cancelled().await })
                .await;
            assert!(result.is_ok());
        });
        Ok((fake_addr, fake_task))
    }

    #[tokio::test]
    async fn chat_dictation_writes_server_drafts_handles_cursor_and_flushes_on_handoff()
    -> Result<(), Box<dyn Error>> {
        let server = VoiceTestServer::start("bs-voice-drafts").await?;
        let pid = server.create_project("proj-dict-ws")?;
        let (owner_link_id, owner_cookie) =
            server.redeem_role_cookie(server.owner_role_id()?).await?;

        let key = DraftKey::new(pid.clone(), DraftScopeKind::ManagerChat, "42");
        let seeded = server
            .fixture
            .context
            .store
            .upsert_draft(
                &key,
                &UpsertServerDraft {
                    body: String::from("Hello"),
                    title: Some(String::from("Preserved title")),
                    attachment_ids: vec![String::from("att-1")],
                    quotes: vec![ServerDraftQuote {
                        quote_id: String::from("q0"),
                        label: String::from("Excerpt"),
                        text: String::from("preserved quote"),
                    }],
                },
                Some(owner_link_id),
            )?
            .ok_or("expected seeded draft")?;
        assert_eq!(seeded.revision, 1);

        let mut events_ws = server.connect_ws_path("/ws", &owner_cookie).await?;
        assert!(matches!(
            recv_server_message(&mut events_ws).await?,
            ServerMessage::Hello { .. }
        ));

        let (fake_addr, fake_task) = spawn_fake_dictation_endpoint(
            Arc::clone(&server.fixture.context),
            key.clone(),
            owner_link_id,
            server.shutdown.clone(),
        )
        .await?;

        let (mut ws, _) =
            tokio_tungstenite::connect_async(format!("ws://{fake_addr}/test-dictate")).await?;
        assert_eq!(
            recv_voice_message(&mut ws).await?,
            VoiceServerMessage::Listening
        );

        ws.send(WsMessage::Binary(vec![0_u8; 32].into())).await?;
        assert_eq!(
            recv_voice_message(&mut ws).await?,
            VoiceServerMessage::DraftUpdated {
                body: String::from("Hello world"),
                revision: 2,
                caret_utf16: 11,
            }
        );
        assert_eq!(
            recv_server_message(&mut events_ws).await?,
            ServerMessage::Changed {
                topic: WireTopic::Drafts
            }
        );

        ws.send(WsMessage::Text(
            serde_json::to_string(&VoiceClientMessage::Cursor { utf16_offset: 0 })?.into(),
        ))
        .await?;
        ws.send(WsMessage::Binary(vec![0_u8; 32].into())).await?;
        assert_eq!(
            recv_voice_message(&mut ws).await?,
            VoiceServerMessage::DraftUpdated {
                body: String::from("Hey Hello world"),
                revision: 3,
                caret_utf16: 3,
            }
        );

        server.fixture.context.handoff_notice.cancel();
        assert_eq!(
            recv_voice_message(&mut ws).await?,
            VoiceServerMessage::DraftUpdated {
                body: String::from("Hey there Hello world"),
                revision: 4,
                caret_utf16: 9,
            }
        );
        assert_eq!(
            recv_voice_message(&mut ws).await?,
            VoiceServerMessage::PausedForRestart
        );

        let persisted = server
            .fixture
            .context
            .store
            .get_draft(&key)?
            .ok_or("expected persisted draft")?;
        assert_eq!(persisted.body, "Hey there Hello world");
        assert_eq!(persisted.revision, 4);
        assert_eq!(persisted.title.as_deref(), Some("Preserved title"));
        assert_eq!(persisted.attachment_ids, vec!["att-1"]);
        assert_eq!(persisted.quotes.len(), 1);
        assert_eq!(persisted.quotes[0].text, "preserved quote");

        server.shutdown.cancel();
        fake_task.await?;
        server.finish().await
    }
}
