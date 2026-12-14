// SPDX-License-Identifier: AGPL-3.0-only

use std::fmt;

use axum::http::HeaderMap;
use beamshift_contracts::ATTACHMENT_FILENAME_HEADER;
use uuid::Uuid;

use crate::vm_files::{header_str, percent_decode_utf8};

const UNIQUE_PREFIX_HEX_CHARS: usize = 8;
const FALLBACK_BASENAME: &str = "upload";
const REPLACEMENT_CHAR: char = '_';
// Linux file systems cap a name at 255 bytes (NAME_MAX). This leaves room for the unique prefix and
// the hidden `.<name>.part` file written while the upload is still streaming.
const MAX_BASENAME_BYTES: usize = 200;
const MAX_KEPT_EXTENSION_BYTES: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentNameHeaderError {
    Missing,
    Unreadable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentFileName(String);

impl AttachmentFileName {
    pub fn from_client_name(client_name: &str) -> Self {
        let unique = Uuid::new_v4().simple().to_string();
        let prefix = &unique[..UNIQUE_PREFIX_HEX_CHARS];
        Self(format!("{prefix}-{}", sanitize_basename(client_name)))
    }

    pub fn sanitized_from_client_name(client_name: &str) -> Self {
        Self(sanitize_basename(client_name))
    }

    pub fn from_headers(headers: &HeaderMap) -> Result<Self, AttachmentNameHeaderError> {
        let client_name = read_client_name_header(headers)?;
        Ok(Self::from_client_name(&client_name))
    }

    pub fn sanitized_from_headers(headers: &HeaderMap) -> Result<Self, AttachmentNameHeaderError> {
        let client_name = read_client_name_header(headers)?;
        Ok(Self::sanitized_from_client_name(&client_name))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn read_client_name_header(headers: &HeaderMap) -> Result<String, AttachmentNameHeaderError> {
    let encoded = header_str(headers, ATTACHMENT_FILENAME_HEADER)
        .ok_or(AttachmentNameHeaderError::Missing)?;
    percent_decode_utf8(encoded).ok_or(AttachmentNameHeaderError::Unreadable)
}

impl fmt::Display for AttachmentFileName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

pub const fn is_shell_safe_path_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'/')
}

fn sanitize_basename(client_name: &str) -> String {
    let mut safe = String::with_capacity(client_name.len());
    for ch in client_name.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            safe.push(ch);
        } else if !safe.ends_with(REPLACEMENT_CHAR) {
            safe.push(REPLACEMENT_CHAR);
        }
    }
    let bounded = truncate_keeping_extension(safe);
    if matches!(bounded.as_str(), "" | "." | "..") {
        String::from(FALLBACK_BASENAME)
    } else {
        bounded
    }
}

fn truncate_keeping_extension(mut name: String) -> String {
    if name.len() <= MAX_BASENAME_BYTES {
        return name;
    }
    let extension = name
        .rfind('.')
        .filter(|&dot| dot > 0 && name.len() - dot <= MAX_KEPT_EXTENSION_BYTES)
        .map(|dot| name.split_off(dot))
        .unwrap_or_default();
    name.truncate(MAX_BASENAME_BYTES - extension.len());
    name.push_str(&extension);
    name
}
