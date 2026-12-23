// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::net::UnixStream;
use tokio::time::timeout;

use super::frame::{ControlFrameError, ControlFrameReader, ControlFrameWriter};
use super::protocol::{
    AuthorizeRequest, AuthorizeResponse, ControlErrorWire, ControlRequest, ControlResponse,
    HandoffRequest, ServerStatus,
};
use super::run_dir::control_socket_path;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const SEND_TIMEOUT: Duration = Duration::from_secs(5);
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);
const HANDOFF_REPLY_TIMEOUT: Duration = Duration::from_secs(75);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlExchangeStage {
    Connect,
    SendRequest,
    AwaitReply,
}

impl fmt::Display for ControlExchangeStage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Connect => "accept the connection",
            Self::SendRequest => "read the request",
            Self::AwaitReply => "reply",
        })
    }
}

#[derive(Debug)]
pub enum ControlClientError {
    Connect {
        path: PathBuf,
        source: io::Error,
    },
    Frame {
        source: ControlFrameError,
    },
    TimedOut {
        stage: ControlExchangeStage,
        limit: Duration,
    },
    ClosedWithoutReply,
    UnexpectedReply {
        reply: Box<ControlResponse>,
    },
    Server(ControlErrorWire),
}

impl ControlClientError {
    #[must_use]
    pub fn is_server_absent(&self) -> bool {
        matches!(
            self,
            Self::Connect { source, .. }
                if matches!(
                    source.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                )
        )
    }
}

impl fmt::Display for ControlClientError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connect { path, .. } => write!(
                formatter,
                "failed to connect to beamshift-server control socket {}",
                path.display()
            ),
            Self::Frame { .. } => {
                formatter.write_str("failed to exchange control message with beamshift-server")
            }
            Self::TimedOut { stage, limit } => write!(
                formatter,
                "beamshift-server did not {stage} within {} ms",
                limit.as_millis()
            ),
            Self::ClosedWithoutReply => {
                formatter.write_str("beamshift-server closed the control connection without reply")
            }
            Self::UnexpectedReply { reply } => write!(
                formatter,
                "beamshift-server returned an unexpected control reply: {reply:?}"
            ),
            Self::Server(err) => write!(formatter, "{err}"),
        }
    }
}

impl Error for ControlClientError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Connect { source, .. } => Some(source),
            Self::Frame { source } => Some(source),
            Self::Server(source) => Some(source),
            Self::TimedOut { .. } | Self::ClosedWithoutReply | Self::UnexpectedReply { .. } => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ControlClient {
    socket_path: PathBuf,
}

impl ControlClient {
    #[must_use]
    pub fn for_data_dir(data_dir: &Path) -> Self {
        Self::new(control_socket_path(data_dir))
    }

    #[must_use]
    pub const fn new(socket_path: PathBuf) -> Self {
        Self { socket_path }
    }

    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub async fn status(&self) -> Result<ServerStatus, ControlClientError> {
        match self.call(&ControlRequest::Status).await? {
            ControlResponse::Status(status) => Ok(*status),
            other => Err(unexpected_reply(other)),
        }
    }

    pub async fn stop(&self) -> Result<(), ControlClientError> {
        match self.call(&ControlRequest::Stop).await? {
            ControlResponse::Stopping => Ok(()),
            other => Err(unexpected_reply(other)),
        }
    }

    pub async fn authorize(
        &self,
        request: AuthorizeRequest,
    ) -> Result<AuthorizeResponse, ControlClientError> {
        match self.call(&ControlRequest::Authorize(request)).await? {
            ControlResponse::Authorized(response) => Ok(*response),
            other => Err(unexpected_reply(other)),
        }
    }

    pub async fn handoff(&self, request: HandoffRequest) -> Result<u32, ControlClientError> {
        match self
            .call_with_timeout(&ControlRequest::Handoff(request), HANDOFF_REPLY_TIMEOUT)
            .await?
        {
            ControlResponse::HandoffAccepted { new_pid } => Ok(new_pid),
            other => Err(unexpected_reply(other)),
        }
    }

    async fn call(&self, request: &ControlRequest) -> Result<ControlResponse, ControlClientError> {
        self.call_with_timeout(request, REPLY_TIMEOUT).await
    }

    async fn call_with_timeout(
        &self,
        request: &ControlRequest,
        reply_timeout: Duration,
    ) -> Result<ControlResponse, ControlClientError> {
        let mut stream = within(ControlExchangeStage::Connect, CONNECT_TIMEOUT, async {
            UnixStream::connect(&self.socket_path)
                .await
                .map_err(|source| ControlClientError::Connect {
                    path: self.socket_path.clone(),
                    source,
                })
        })
        .await?;

        within(ControlExchangeStage::SendRequest, SEND_TIMEOUT, async {
            ControlFrameWriter::new(&mut stream)
                .write(request)
                .await
                .map_err(|source| ControlClientError::Frame { source })
        })
        .await?;

        let response = within(ControlExchangeStage::AwaitReply, reply_timeout, async {
            ControlFrameReader::new(&mut stream)
                .read::<ControlResponse>()
                .await
                .map_err(|source| ControlClientError::Frame { source })
        })
        .await?;

        match response {
            Some(ControlResponse::Error(err)) => Err(ControlClientError::Server(err)),
            Some(other) => Ok(other),
            None => Err(ControlClientError::ClosedWithoutReply),
        }
    }
}

async fn within<T>(
    stage: ControlExchangeStage,
    limit: Duration,
    work: impl Future<Output = Result<T, ControlClientError>>,
) -> Result<T, ControlClientError> {
    timeout(limit, work)
        .await
        .map_err(|_| ControlClientError::TimedOut { stage, limit })?
}

fn unexpected_reply(reply: ControlResponse) -> ControlClientError {
    ControlClientError::UnexpectedReply {
        reply: Box::new(reply),
    }
}
