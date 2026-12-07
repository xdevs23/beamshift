// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::io;

use beamshift_core::host_command::{
    HostCommandDecision, HostCommandId, HostCommandIdBlank, HostPrompt, HostPromptKind,
    NewHostCommandRequest,
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt};
use uuid::Uuid;

// Protocol limit: one request line from the in-VM `hostdo` client is at most 64 KiB.
pub const MAX_REQUEST_LINE_BYTES: u64 = 64 * 1024;

#[derive(Debug, Deserialize)]
struct SocketRequestWire {
    #[serde(default)]
    id: Option<String>,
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

#[derive(Debug)]
pub enum RequestLineRefusal {
    Read(io::Error),
    PeerClosedBeforeRequest,
    TooLong,
    Unterminated,
    InvalidJson(serde_json::Error),
    BlankId(HostCommandIdBlank),
}

impl RequestLineRefusal {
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
            Self::TooLong => write!(
                formatter,
                "Request is longer than {MAX_REQUEST_LINE_BYTES} bytes."
            ),
            Self::Unterminated => formatter.write_str("Request line must end with a newline."),
            Self::InvalidJson(_) => formatter.write_str("Request is not valid request JSON."),
            Self::BlankId(_) => formatter.write_str("Request id cannot be empty."),
        }
    }
}

impl Error for RequestLineRefusal {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Read(source) => Some(source),
            Self::InvalidJson(source) => Some(source),
            Self::BlankId(source) => Some(source),
            Self::PeerClosedBeforeRequest | Self::TooLong | Self::Unterminated => None,
        }
    }
}

/// Reads one newline-terminated request of at most [`MAX_REQUEST_LINE_BYTES`] bytes and parses it
/// into a pending host command request, generating an id when the client sent none.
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
    parse_request(wire)
}

fn parse_request(wire: SocketRequestWire) -> Result<NewHostCommandRequest, RequestLineRefusal> {
    let raw_id = wire
        .id
        .filter(|id| !id.trim().is_empty())
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let id = HostCommandId::new(&raw_id).map_err(RequestLineRefusal::BlankId)?;
    Ok(NewHostCommandRequest {
        id,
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
    })
}

/// Encodes the reply line for a decided request.
pub fn encode_decision_line(decision: &HostCommandDecision) -> Result<Vec<u8>, serde_json::Error> {
    encode_reply_line(&match decision {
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

/// Encodes the denial line sent when a request cannot be recorded for a decision.
pub fn encode_refusal_line(reason: &str) -> Result<Vec<u8>, serde_json::Error> {
    encode_reply_line(&SocketReplyWire::Denied {
        approved: false,
        reason,
    })
}

fn encode_reply_line(reply: &SocketReplyWire<'_>) -> Result<Vec<u8>, serde_json::Error> {
    let mut line = serde_json::to_vec(reply)?;
    line.push(b'\n');
    Ok(line)
}
