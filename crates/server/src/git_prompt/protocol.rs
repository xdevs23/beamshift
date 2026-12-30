// SPDX-License-Identifier: AGPL-3.0-only

use std::fmt;
use std::io::{self, BufRead, Read};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt};

pub(crate) const MAX_SOCKET_LINE_BYTES: usize = 64 * 1024;
pub(crate) const MAX_TOKEN_FILE_BYTES: usize = 256;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct SecretValue(Vec<u8>);

impl SecretValue {
    #[must_use]
    pub(crate) fn from_string(value: String) -> Self {
        Self(value.into_bytes())
    }

    #[must_use]
    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    #[must_use]
    pub(crate) fn into_string(mut self) -> String {
        let bytes = std::mem::take(&mut self.0);
        String::from_utf8(bytes).unwrap_or_default()
    }
}

impl Drop for SecretValue {
    fn drop(&mut self) {
        self.0.fill(0);
        self.0.clear();
    }
}

impl fmt::Debug for SecretValue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("<redacted>")
    }
}

impl fmt::Display for SecretValue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("<redacted>")
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AskpassSocketRequest {
    pub(crate) token: String,
    pub(crate) prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) ssh_askpass_prompt: Option<String>,
}

impl fmt::Debug for AskpassSocketRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AskpassSocketRequest")
            .field("token", &"<redacted>")
            .field("prompt", &self.prompt)
            .field("ssh_askpass_prompt", &self.ssh_askpass_prompt)
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "kebab-case")]
pub(crate) enum AskpassSocketResponse {
    Submit { value: String },
    Cancel,
}

impl fmt::Debug for AskpassSocketResponse {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Submit { .. } => formatter
                .debug_struct("Submit")
                .field("value", &"<redacted>")
                .finish(),
            Self::Cancel => formatter.write_str("Cancel"),
        }
    }
}

#[must_use]
pub(crate) fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (&lhs, &rhs) in left.iter().zip(right.iter()) {
        diff |= lhs ^ rhs;
    }
    diff == 0
}

pub(crate) fn read_bounded_line(
    reader: &mut impl BufRead,
    max_bytes: usize,
) -> io::Result<Option<String>> {
    let mut buf = Vec::new();
    let limit = u64::try_from(max_bytes.saturating_add(1)).unwrap_or(u64::MAX);
    let read = reader.take(limit).read_until(b'\n', &mut buf)?;
    if read == 0 {
        return Ok(None);
    }
    if buf.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "askpass protocol frame exceeded size limit",
        ));
    }
    while buf
        .last()
        .is_some_and(|&byte| byte == b'\n' || byte == b'\r')
    {
        buf.truncate(buf.len() - 1);
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

pub(crate) async fn read_bounded_line_async(
    reader: &mut (impl AsyncBufRead + Unpin),
    max_bytes: usize,
) -> io::Result<Option<String>> {
    let mut buf = Vec::new();
    let limit = u64::try_from(max_bytes.saturating_add(1)).unwrap_or(u64::MAX);
    let read = reader.take(limit).read_until(b'\n', &mut buf).await?;
    if read == 0 {
        return Ok(None);
    }
    if buf.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "askpass protocol frame exceeded size limit",
        ));
    }
    while buf
        .last()
        .is_some_and(|&byte| byte == b'\n' || byte == b'\r')
    {
        buf.truncate(buf.len() - 1);
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}
