// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::io;

use beamshift_core::host_command::{
    HostCommandDecision, HostCommandId, HostPrompt, HostPromptKind, NewHostCommandRequest,
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt};
use uuid::Uuid;

pub const MAX_REQUEST_LINE_BYTES: u64 = 64 * 1024;

#[derive(Debug, Deserialize)]
struct SocketRequestWire {
    #[serde(default)]
    vm_id: String,
    #[serde(default)]
    project: String,
    #[serde(default)]
    cwd: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    command: String,
    #[serde(default)]
    detached: bool,
    #[serde(default)]
    prompt: Option<SocketPromptWire>,
}

#[derive(Debug, Deserialize)]
struct SocketPromptWire {
    kind: SocketPromptKindWire,
    #[serde(default)]
    text: String,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SocketPromptKindWire {
    Input,
    Notification,
}

#[derive(Serialize)]
#[serde(untagged)]
enum SocketReplyWire<'a> {
    Approved { approved: bool },
    Denied { approved: bool, reason: &'a str },
    Answered { answer: &'a str },
    Acknowledged { acknowledged: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HostdoStatusKind {
    Queued,
    Delivered,
}

#[derive(Serialize)]
struct SocketStatusWire<'a> {
    status: HostdoStatusKind,
    message: &'a str,
}

#[derive(Debug)]
pub enum RequestLineRefusal {
    Read(io::Error),
    PeerClosedBeforeRequest,
    TimedOut,
    TooLong,
    Unterminated,
    InvalidJson(serde_json::Error),
}

impl RequestLineRefusal {
    #[must_use]
    pub const fn peer_left(&self) -> bool {
        matches!(self, Self::Read(_) | Self::PeerClosedBeforeRequest)
    }
}

impl fmt::Display for RequestLineRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(_) => formatter.write_str("Could not read the request."),
            Self::PeerClosedBeforeRequest => {
                formatter.write_str("Connection closed before a request arrived.")
            }
            Self::TimedOut => formatter.write_str("Request did not arrive in time."),
            Self::TooLong => write!(
                formatter,
                "Request is longer than {MAX_REQUEST_LINE_BYTES} bytes."
            ),
            Self::Unterminated => formatter.write_str("Request line must end with a newline."),
            Self::InvalidJson(_) => formatter.write_str("Request is not valid request JSON."),
        }
    }
}

impl Error for RequestLineRefusal {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Read(source) => Some(source),
            Self::InvalidJson(source) => Some(source),
            Self::PeerClosedBeforeRequest | Self::TimedOut | Self::TooLong | Self::Unterminated => {
                None
            }
        }
    }
}

/// # Errors
pub async fn read_request<R>(reader: &mut R) -> Result<NewHostCommandRequest, RequestLineRefusal>
where
    R: AsyncBufRead + Unpin,
{
    let mut line = Vec::new();
    let read = (&mut *reader)
        .take(MAX_REQUEST_LINE_BYTES + 1)
        .read_until(b'\n', &mut line)
        .await
        .map_err(RequestLineRefusal::Read)?;
    if read == 0 {
        return Err(RequestLineRefusal::PeerClosedBeforeRequest);
    }
    if line.pop() != Some(b'\n') {
        return Err(
            if u64::try_from(read).is_ok_and(|bytes| bytes <= MAX_REQUEST_LINE_BYTES) {
                RequestLineRefusal::Unterminated
            } else {
                RequestLineRefusal::TooLong
            },
        );
    }
    let wire: SocketRequestWire =
        serde_json::from_slice(&line).map_err(RequestLineRefusal::InvalidJson)?;
    Ok(parse_request(wire))
}

fn parse_request(wire: SocketRequestWire) -> NewHostCommandRequest {
    NewHostCommandRequest {
        id: HostCommandId::from(Uuid::new_v4()),
        vm_id: wire.vm_id.trim().to_owned(),
        project: wire.project.trim().to_owned(),
        cwd: wire.cwd.trim().to_owned(),
        description: wire.description.trim().to_owned(),
        reason: wire.reason.trim().to_owned(),
        command: wire.command,
        detached: wire.detached,
        prompt: wire.prompt.map(|prompt| HostPrompt {
            kind: match prompt.kind {
                SocketPromptKindWire::Input => HostPromptKind::Input,
                SocketPromptKindWire::Notification => HostPromptKind::Notification,
            },
            text: prompt.text,
        }),
    }
}

/// # Errors
pub fn encode_decision_line(decision: &HostCommandDecision) -> Result<Vec<u8>, serde_json::Error> {
    encode_line(&match decision {
        HostCommandDecision::Approve => SocketReplyWire::Approved { approved: true },
        HostCommandDecision::Deny { reason } => SocketReplyWire::Denied {
            approved: false,
            reason,
        },
        HostCommandDecision::Answer(answer) => SocketReplyWire::Answered {
            answer: answer.expose(),
        },
        HostCommandDecision::Acknowledge => SocketReplyWire::Acknowledged { acknowledged: true },
    })
}

/// # Errors
pub fn encode_refusal_line(reason: &str) -> Result<Vec<u8>, serde_json::Error> {
    encode_line(&SocketReplyWire::Denied {
        approved: false,
        reason,
    })
}

/// # Errors
pub fn encode_status_line(
    status: HostdoStatusKind,
    message: &str,
) -> Result<Vec<u8>, serde_json::Error> {
    encode_line(&SocketStatusWire { status, message })
}

fn encode_line(reply: &impl Serialize) -> Result<Vec<u8>, serde_json::Error> {
    let mut line = serde_json::to_vec(reply)?;
    line.push(b'\n');
    Ok(line)
}
