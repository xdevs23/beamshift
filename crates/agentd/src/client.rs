// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use beamshift_agent_protocol::{
    AGENT_PROTOCOL_VERSION, AgentErrorCode, AgentdClientConfig, AgentdToHost, HostToAgentd,
};
use futures_util::{SinkExt, StreamExt};
use http::HeaderValue;
use http::header::AUTHORIZATION;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tracing::{debug, info, warn};

use crate::driver::{DriverRegistry, LiveSessionHandle, TurnRequest, emit_event};

const INITIAL_RECONNECT_DELAY: Duration = Duration::from_secs(1);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub enum ClientError {
    ReadConfig {
        path: String,
        source: io::Error,
    },
    ParseConfig {
        path: String,
        source: serde_json::Error,
    },
    InvalidAuthHeader {
        source: http::header::InvalidHeaderValue,
    },
    BuildRequest {
        source: tokio_tungstenite::tungstenite::Error,
    },
    SignalSetup {
        source: io::Error,
    },
}

impl fmt::Display for ClientError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReadConfig { path, source } => {
                write!(formatter, "failed to read agentd config {path}: {source}")
            }
            Self::ParseConfig { path, source } => {
                write!(formatter, "failed to parse agentd config {path}: {source}")
            }
            Self::InvalidAuthHeader { source } => {
                write!(formatter, "invalid agentd authorization token: {source}")
            }
            Self::BuildRequest { source } => {
                write!(formatter, "invalid agentd websocket url: {source}")
            }
            Self::SignalSetup { source } => {
                write!(
                    formatter,
                    "failed to install shutdown signal handler: {source}"
                )
            }
        }
    }
}

impl Error for ClientError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ReadConfig { source, .. } | Self::SignalSetup { source } => Some(source),
            Self::ParseConfig { source, .. } => Some(source),
            Self::InvalidAuthHeader { source } => Some(source),
            Self::BuildRequest { source } => Some(source),
        }
    }
}

pub async fn run_client(
    config_path: &Path,
    registry: Arc<DriverRegistry>,
) -> Result<(), ClientError> {
    let raw = tokio::fs::read_to_string(config_path)
        .await
        .map_err(|source| ClientError::ReadConfig {
            path: config_path.display().to_string(),
            source,
        })?;
    let config: AgentdClientConfig =
        serde_json::from_str(&raw).map_err(|source| ClientError::ParseConfig {
            path: config_path.display().to_string(),
            source,
        })?;

    let mut sigterm =
        signal(SignalKind::terminate()).map_err(|source| ClientError::SignalSetup { source })?;
    let mut backoff = INITIAL_RECONNECT_DELAY;

    loop {
        let request = build_ws_request(&config)?;
        info!(url = %config.url, "connecting to beamshift host");
        let connect_outcome = tokio::select! {
            res = connect_async(request) => res,
            _ = tokio::signal::ctrl_c() => {
                info!("received SIGINT during connect, exiting");
                return Ok(());
            }
            _ = sigterm.recv() => {
                info!("received SIGTERM during connect, exiting");
                return Ok(());
            }
        };

        match connect_outcome {
            Ok((stream, _response)) => {
                backoff = INITIAL_RECONNECT_DELAY;
                info!(url = %config.url, "connected to beamshift host");
                let shutdown = run_connection(stream, Arc::clone(&registry), &mut sigterm).await;
                if shutdown {
                    return Ok(());
                }
                warn!("disconnected from beamshift host, reconnecting");
            }
            Err(err) => {
                warn!(error = %err, delay_secs = backoff.as_secs(), "failed to connect to beamshift host");
            }
        }

        tokio::select! {
            () = tokio::time::sleep(backoff) => {}
            _ = tokio::signal::ctrl_c() => {
                info!("received SIGINT during reconnect wait, exiting");
                return Ok(());
            }
            _ = sigterm.recv() => {
                info!("received SIGTERM during reconnect wait, exiting");
                return Ok(());
            }
        }
        backoff = backoff
            .checked_mul(2)
            .map_or(MAX_RECONNECT_DELAY, |next| next.min(MAX_RECONNECT_DELAY));
    }
}

fn build_ws_request(config: &AgentdClientConfig) -> Result<http::Request<()>, ClientError> {
    let mut request = config
        .url
        .as_str()
        .into_client_request()
        .map_err(|source| ClientError::BuildRequest { source })?;
    let auth_value = HeaderValue::from_str(&format!("Bearer {}", config.token.as_str()))
        .map_err(|source| ClientError::InvalidAuthHeader { source })?;
    if request
        .headers_mut()
        .insert(AUTHORIZATION, auth_value)
        .is_some()
    {
        debug!("replaced existing authorization header on websocket request");
    }
    Ok(request)
}

async fn run_connection<S>(
    stream: tokio_tungstenite::WebSocketStream<S>,
    registry: Arc<DriverRegistry>,
    sigterm: &mut tokio::signal::unix::Signal,
) -> bool
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (mut ws_tx, mut ws_rx) = stream.split();
    let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<AgentdToHost>();
    let mut discovery_tasks = JoinSet::new();
    let mut active_session: Option<LiveSessionHandle> = None;

    emit_event(
        &outbound_tx,
        AgentdToHost::Hello {
            protocol_version: AGENT_PROTOCOL_VERSION,
            capabilities: vec![
                "discover".to_owned(),
                "session".to_owned(),
                "fork".to_owned(),
                "compact".to_owned(),
            ],
        },
    );

    let mut shutdown_requested = false;

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                info!("received SIGINT, shutting down agentd");
                shutdown_requested = true;
                break;
            }
            _ = sigterm.recv() => {
                info!("received SIGTERM, shutting down agentd");
                shutdown_requested = true;
                break;
            }
            Some(join_res) = discovery_tasks.join_next(), if !discovery_tasks.is_empty() => {
                if let Err(err) = join_res {
                    warn!(error = %err, "catalog discovery task failed");
                }
            }
            outbound = outbound_rx.recv() => {
                let Some(message) = outbound else {
                    break;
                };
                let encoded = match serde_json::to_string(&message) {
                    Ok(json) => json,
                    Err(err) => {
                        warn!(error = %err, "failed to serialize outbound agentd message");
                        continue;
                    }
                };
                if let Err(err) = ws_tx.send(Message::Text(encoded.into())).await {
                    warn!(error = %err, "failed to send websocket text frame");
                    break;
                }
            }
            incoming = ws_rx.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        handle_host_text(
                            text.as_str(),
                            &registry,
                            &outbound_tx,
                            &mut discovery_tasks,
                            &mut active_session,
                        )
                        .await;
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if let Err(err) = ws_tx.send(Message::Pong(payload)).await {
                            warn!(error = %err, "failed to reply to websocket ping");
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) => {
                        info!("host closed websocket connection");
                        break;
                    }
                    Some(Ok(Message::Binary(_) | Message::Pong(_) | Message::Frame(_))) => {}
                    Some(Err(err)) => {
                        warn!(error = %err, "websocket read error");
                        break;
                    }
                    None => break,
                }
            }
        }
    }

    discovery_tasks.abort_all();
    while let Some(res) = discovery_tasks.join_next().await {
        if let Err(err) = res {
            debug!(error = %err, "aborted discovery task on disconnect");
        }
    }
    if let Some(session) = active_session.take()
        && let Err(err) = session.close().await
    {
        warn!(error = %err, "failed to close active session on disconnect");
    }
    if let Err(err) = ws_tx.close().await {
        debug!(error = %err, "websocket close frame send ended with error");
    }

    shutdown_requested
}

async fn handle_host_text(
    text: &str,
    registry: &Arc<DriverRegistry>,
    outbound_tx: &mpsc::UnboundedSender<AgentdToHost>,
    discovery_tasks: &mut JoinSet<()>,
    active_session: &mut Option<LiveSessionHandle>,
) {
    let command: HostToAgentd = match serde_json::from_str(text) {
        Ok(cmd) => cmd,
        Err(err) => {
            warn!(error = %err, "failed to parse host command");
            emit_command_error(
                outbound_tx,
                String::new(),
                AgentErrorCode::InvalidRequest,
                format!("invalid host message: {err}"),
            );
            return;
        }
    };

    match command {
        HostToAgentd::DiscoverCatalog {
            request_id,
            harnesses,
        } => {
            let reg = Arc::clone(registry);
            let tx = outbound_tx.clone();
            let handle = discovery_tasks.spawn(async move {
                let (discovered, errors) = reg.discover(&harnesses).await;
                emit_event(
                    &tx,
                    AgentdToHost::CatalogResult {
                        request_id,
                        harnesses: discovered,
                        errors,
                    },
                );
            });
            debug!(?handle, "spawned catalog discovery task");
        }
        HostToAgentd::StartSession { request_id, spec } => {
            handle_start_session(request_id, spec, registry, outbound_tx, active_session).await;
        }
        HostToAgentd::RunTurn {
            request_id,
            turn_id,
            prompt,
            model,
            reasoning_effort,
        } => {
            handle_run_turn(
                request_id,
                TurnRequest {
                    turn_id,
                    prompt,
                    model,
                    reasoning_effort,
                },
                outbound_tx,
                active_session.as_ref(),
            )
            .await;
        }
        HostToAgentd::CancelTurn {
            request_id,
            turn_id,
        } => {
            handle_cancel_turn(request_id, turn_id, outbound_tx, active_session.as_ref()).await;
        }
        HostToAgentd::ForkSession {
            request_id,
            source_session_id,
            target_entry_id,
        } => {
            handle_fork_session(
                request_id,
                source_session_id,
                target_entry_id,
                outbound_tx,
                active_session.as_ref(),
            )
            .await;
        }
        HostToAgentd::CompactSession {
            request_id,
            instructions,
        } => {
            handle_compact_session(
                request_id,
                instructions,
                outbound_tx,
                active_session.as_ref(),
            )
            .await;
        }
        HostToAgentd::CloseSession { request_id } => {
            handle_close_session(request_id, outbound_tx, active_session).await;
        }
    }
}

fn emit_command_error(
    outbound_tx: &mpsc::UnboundedSender<AgentdToHost>,
    request_id: String,
    code: AgentErrorCode,
    message: String,
) {
    emit_event(
        outbound_tx,
        AgentdToHost::CommandError {
            request_id,
            code,
            message,
        },
    );
}

async fn handle_start_session(
    request_id: String,
    spec: beamshift_agent_protocol::StartSessionSpec,
    registry: &Arc<DriverRegistry>,
    outbound_tx: &mpsc::UnboundedSender<AgentdToHost>,
    active_session: &mut Option<LiveSessionHandle>,
) {
    if let Some(existing) = active_session.take()
        && let Err(err) = existing.close().await
    {
        warn!(error = %err, "failed to close prior session before start");
    }
    let harness = spec.harness;
    let Some(driver) = registry.get(harness) else {
        emit_command_error(
            outbound_tx,
            request_id,
            AgentErrorCode::UnsupportedHarness,
            format!("unsupported harness: {harness:?}"),
        );
        return;
    };
    match driver.start_session(spec, outbound_tx.clone()).await {
        Ok(started) => {
            *active_session = Some(started.handle);
            emit_event(
                outbound_tx,
                AgentdToHost::SessionReady {
                    request_id,
                    session_id: started.session_id,
                    harness,
                },
            );
        }
        Err(err) => {
            emit_command_error(
                outbound_tx,
                request_id,
                AgentErrorCode::SessionStartFailed,
                err.to_string(),
            );
        }
    }
}

async fn handle_run_turn(
    request_id: String,
    request: TurnRequest,
    outbound_tx: &mpsc::UnboundedSender<AgentdToHost>,
    active_session: Option<&LiveSessionHandle>,
) {
    let Some(session) = active_session else {
        emit_command_error(
            outbound_tx,
            request_id,
            AgentErrorCode::SessionNotActive,
            "no active session".to_owned(),
        );
        return;
    };
    let turn_id = request.turn_id.clone();
    match session.run_turn(request).await {
        Ok(()) => emit_event(
            outbound_tx,
            AgentdToHost::TurnAccepted {
                request_id,
                turn_id,
            },
        ),
        Err(err) => emit_command_error(
            outbound_tx,
            request_id,
            AgentErrorCode::TurnFailed,
            err.to_string(),
        ),
    }
}

async fn handle_cancel_turn(
    request_id: String,
    turn_id: String,
    outbound_tx: &mpsc::UnboundedSender<AgentdToHost>,
    active_session: Option<&LiveSessionHandle>,
) {
    let Some(session) = active_session else {
        emit_command_error(
            outbound_tx,
            request_id,
            AgentErrorCode::SessionNotActive,
            "no active session".to_owned(),
        );
        return;
    };
    if let Err(err) = session.cancel_turn(turn_id).await {
        emit_command_error(outbound_tx, request_id, err.error_code(), err.to_string());
    }
}

async fn handle_fork_session(
    request_id: String,
    source_session_id: String,
    target_entry_id: Option<String>,
    outbound_tx: &mpsc::UnboundedSender<AgentdToHost>,
    active_session: Option<&LiveSessionHandle>,
) {
    let Some(session) = active_session else {
        emit_command_error(
            outbound_tx,
            request_id,
            AgentErrorCode::SessionNotActive,
            "no active session".to_owned(),
        );
        return;
    };
    match session
        .fork_session(source_session_id, target_entry_id)
        .await
    {
        Ok(session_id) => {
            emit_event(
                outbound_tx,
                AgentdToHost::ForkResult {
                    request_id,
                    session_id,
                },
            );
        }
        Err(err) => emit_command_error(outbound_tx, request_id, err.error_code(), err.to_string()),
    }
}

async fn handle_compact_session(
    request_id: String,
    instructions: Option<String>,
    outbound_tx: &mpsc::UnboundedSender<AgentdToHost>,
    active_session: Option<&LiveSessionHandle>,
) {
    let Some(session) = active_session else {
        emit_command_error(
            outbound_tx,
            request_id,
            AgentErrorCode::SessionNotActive,
            "no active session".to_owned(),
        );
        return;
    };
    match session.compact_session(instructions).await {
        Ok(summary) => {
            emit_event(
                outbound_tx,
                AgentdToHost::CompactResult {
                    request_id,
                    summary,
                },
            );
        }
        Err(err) => emit_command_error(outbound_tx, request_id, err.error_code(), err.to_string()),
    }
}

async fn handle_close_session(
    request_id: String,
    outbound_tx: &mpsc::UnboundedSender<AgentdToHost>,
    active_session: &mut Option<LiveSessionHandle>,
) {
    if let Some(session) = active_session.take()
        && let Err(err) = session.close().await
    {
        emit_command_error(outbound_tx, request_id, err.error_code(), err.to_string());
        return;
    }
    emit_event(outbound_tx, AgentdToHost::SessionClosed { request_id });
}
