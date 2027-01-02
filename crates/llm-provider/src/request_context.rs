// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use sha2::{Digest, Sha256};

const SCOPE_DOMAIN_SEPARATOR: &[u8] = b"beamshift:llm:request_scope:v1:";
const IDENTITY_TAG_HEX_BYTES: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestContextError {
    EmptyScope,
}

impl fmt::Display for RequestContextError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyScope => formatter.write_str("request context scope must not be empty"),
        }
    }
}

impl Error for RequestContextError {}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RequestContext {
    identity_tag: String,
}

impl RequestContext {
    pub fn from_opaque_scope(scope: &str) -> Result<Self, RequestContextError> {
        let trimmed = scope.trim();
        if trimmed.is_empty() {
            return Err(RequestContextError::EmptyScope);
        }
        let mut hasher = Sha256::new();
        hasher.update(SCOPE_DOMAIN_SEPARATOR);
        hasher.update(trimmed.as_bytes());
        let digest = hasher.finalize();
        let identity_tag = encode_hex_lower(&digest[..IDENTITY_TAG_HEX_BYTES]);
        Ok(Self { identity_tag })
    }

    #[must_use]
    pub fn identity_tag(&self) -> &str {
        &self.identity_tag
    }
}

fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(char::from(HEX[usize::from(byte >> 4)]));
        out.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    out
}
