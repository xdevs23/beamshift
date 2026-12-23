// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::pin::pin;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use beamshift_contracts::{VoiceClientMessage, VoiceErrorCode, VoiceServerMessage};
use beamshift_core::access::Permission;
use beamshift_core::terminal::{TabId, TabKind};
use beamshift_daemon_protocol::client::DaemonClientError;
use beamshift_voice::{
    AudioRejected, RecognizerLease, SampleRate, VoiceError, VoicePrepProgress, VoiceSession,
};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::watch;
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

enum VoiceTarget {
    Terminal(TabId),
    BrowserText,
}

impl fmt::Display for VoiceTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Terminal(tab_id) => write!(formatter, "tab {tab_id}"),
            Self::BrowserText => formatter.write_str("browser-text"),
        }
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
    State(context): State<Arc<ServerContext>>,
) -> Response {
    if !session.allows_any_project(Permission::ProjectManagerWrite)
        && !session.allows_any_project(Permission::ProjectVmUse)
    {
        return ApiError::forbidden(
            "forbidden",
            "You do not have permission to perform this action.",
        )
        .into_response();
    }
    let socket_guard =
        match register_and_verify_socket(&context, &session, SocketPermissionCheck::Dictate, false)
            .await
        {
            Ok(guard) => guard,
            Err(rejection) => return rejection.into_response(),
        };
    let expires_at = session.session.effective_expires_at();
    upgrade.on_upgrade(move |socket| {
        serve_voice(
            socket,
            VoiceTarget::BrowserText,
            expires_at,
            socket_guard,
            context,
        )
    })
}

async fn serve_voice(
    socket: WebSocket,
    target: VoiceTarget,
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
            let outcome = run_dictation(&mut sink, &mut stream, &target, &context, &stop).await;
            stop.cancel();
            outcome
        },
        expiry_watcher
    );
    match &end {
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
    if let Some(message) = end.farewell()
        && let Err(error) = send_voice_message(&mut sink, &message).await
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
    drop(socket_guard);
}

async fn run_dictation(
    sink: &mut VoiceSink,
    stream: &mut VoiceStream,
    target: &VoiceTarget,
    context: &ServerContext,
    stop: &CancellationToken,
) -> DictationEnd {
    let restart = &context.handoff_notice;
    let started = async {
        let sample_rate = await_start(sink, stream, stop, restart).await?;
        let lease = prepare_recognizer(sink, stream, context, stop).await?;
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
    stop: &CancellationToken,
    restart: &CancellationToken,
) -> Result<SampleRate, DictationEnd> {
    loop {
        tokio::select! {
            () = restart.cancelled() => return Err(DictationEnd::ServerRestarting),
            () = stop.cancelled() => return Err(DictationEnd::ServerShutdown),
            frame = stream.next() => match read_frame(frame) {
                ClientFrame::Control(VoiceClientMessage::Start { sample_rate }) => {
                    return SampleRate::new(sample_rate).ok_or(DictationEnd::Failed(
                        DictationFailure::UnsupportedSampleRate(sample_rate),
                    ));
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
    context: &ServerContext,
    stop: &CancellationToken,
) -> Result<RecognizerLease, DictationEnd> {
    let (progress_sender, mut progress) = watch::channel(None);
    let mut preparing = pin!(context.voice.prepare(&context.shutdown, |update| {
        progress_sender.send_modify(|latest| *latest = Some(update));
    }));
    loop {
        tokio::select! {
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

async fn listen(
    sink: &mut VoiceSink,
    stream: &mut VoiceStream,
    target: &VoiceTarget,
    context: &ServerContext,
    stop: &CancellationToken,
    mut session: VoiceSession,
) -> DictationEnd {
    loop {
        tokio::select! {
            () = context.handoff_notice.cancelled() => {
                session.cancel();
                return DictationEnd::ServerRestarting;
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

async fn finish_dictation(
    sink: &mut VoiceSink,
    stream: &mut VoiceStream,
    target: &VoiceTarget,
    context: &ServerContext,
    stop: &CancellationToken,
    mut session: VoiceSession,
) -> DictationEnd {
    if let Err(error) = session.stop().await {
        return DictationEnd::Failed(DictationFailure::Voice(error));
    }
    loop {
        tokio::select! {
            () = context.handoff_notice.cancelled() => {
                session.cancel();
                return DictationEnd::ServerRestarting;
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
                ClientFrame::Control(VoiceClientMessage::Start { .. } | VoiceClientMessage::Stop)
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

async fn ended_without_stop(session: VoiceSession) -> DictationEnd {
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
    target: &VoiceTarget,
    text: String,
) -> Result<(), DictationEnd> {
    match target {
        VoiceTarget::Terminal(tab_id) => context
            .daemon
            .write_input(tab_id, text.as_bytes())
            .await
            .map_err(|error| DictationEnd::Failed(DictationFailure::TerminalClosed(error))),
        VoiceTarget::BrowserText => {
            send_status(sink, &VoiceServerMessage::Transcript { text }).await
        }
    }
}

fn push_pcm(session: &VoiceSession, frame: &[u8]) -> Result<(), DictationFailure> {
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
    fn can_reach_client(&self) -> bool {
        !matches!(self, Self::ClientLeft | Self::SocketFailed(_))
    }

    fn farewell(&self) -> Option<VoiceServerMessage> {
        match self {
            Self::Finished => Some(VoiceServerMessage::Done),
            Self::ServerRestarting => Some(VoiceServerMessage::Error {
                code: VoiceErrorCode::ServerRestarting,
                message: client_message(VoiceErrorCode::ServerRestarting).to_owned(),
            }),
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
}

impl DictationFailure {
    fn client_error(&self) -> (VoiceErrorCode, &'static str) {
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
        };
        (code, client_message(code))
    }
}

fn client_message(code: VoiceErrorCode) -> &'static str {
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
        }
    }
}

impl Error for DictationFailure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::UnsupportedSampleRate(_) | Self::RecognizerOverloaded => None,
            Self::Voice(source) => Some(source),
            Self::TerminalClosed(source) => Some(source),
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
