// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use crate::llm::{DeclaredCapabilities, ProviderInstanceId, ProviderKind, WireFormat};

#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    #[must_use]
    pub fn expose_secret(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[must_use]
    pub fn masked_preview(&self) -> String {
        let count = self.0.chars().count();
        if count <= 12 {
            return String::from("****");
        }
        let prefix: String = self.0.chars().take(3).collect();
        let suffix: String = self.0.chars().skip(count - 4).collect();
        format!("{prefix}...{suffix}")
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("[REDACTED]")
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("[REDACTED]")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderConfigError {
    EmptyDisplayName,
    EmptyBaseUrl,
    UnsupportedBaseUrlScheme,
    InvalidBaseUrlCharacter,
    MissingBaseUrlHost,
    BaseUrlContainsUserinfo,
    BaseUrlContainsQueryOrFragment,
    EmptyHeaderName,
    InvalidHeaderName { name: String },
    ReservedHeaderName { name: String },
    InvalidHeaderValue { name: String },
    DuplicateHeaderName { name: String },
    EmptySecret,
}

impl fmt::Display for ProviderConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyDisplayName => {
                formatter.write_str("provider instance display name must not be empty")
            }
            Self::EmptyBaseUrl => formatter.write_str("provider base URL must not be empty"),
            Self::UnsupportedBaseUrlScheme => {
                formatter.write_str("provider base URL must use http or https")
            }
            Self::InvalidBaseUrlCharacter => {
                formatter.write_str("provider base URL contains invalid characters")
            }
            Self::MissingBaseUrlHost => {
                formatter.write_str("provider base URL must include a non-empty host")
            }
            Self::BaseUrlContainsUserinfo => {
                formatter.write_str("provider base URL must not contain userinfo credentials")
            }
            Self::BaseUrlContainsQueryOrFragment => {
                formatter.write_str("provider base URL must not contain a query string or fragment")
            }
            Self::EmptyHeaderName => formatter.write_str("provider header name must not be empty"),
            Self::InvalidHeaderName { name } => {
                write!(formatter, "invalid provider header name: {name}")
            }
            Self::ReservedHeaderName { name } => {
                write!(
                    formatter,
                    "reserved or forbidden header is not allowed as a custom header: {name}"
                )
            }
            Self::InvalidHeaderValue { name } => {
                write!(
                    formatter,
                    "invalid provider header value for header: {name}"
                )
            }
            Self::DuplicateHeaderName { name } => {
                write!(formatter, "duplicate provider header name: {name}")
            }
            Self::EmptySecret => formatter.write_str("provider secret must not be empty"),
        }
    }
}

impl Error for ProviderConfigError {}

fn validate_authority(authority: &str) -> Result<(), ProviderConfigError> {
    if authority.is_empty() {
        return Err(ProviderConfigError::MissingBaseUrlHost);
    }
    if authority.contains('@') {
        return Err(ProviderConfigError::BaseUrlContainsUserinfo);
    }
    if let Some(after_open) = authority.strip_prefix('[') {
        let Some(close_idx) = after_open.find(']') else {
            return Err(ProviderConfigError::InvalidBaseUrlCharacter);
        };
        let host = &after_open[..close_idx];
        if host.is_empty() {
            return Err(ProviderConfigError::MissingBaseUrlHost);
        }
        let remainder = &after_open[close_idx + 1..];
        if !remainder.is_empty() {
            let Some(port) = remainder.strip_prefix(':') else {
                return Err(ProviderConfigError::InvalidBaseUrlCharacter);
            };
            if port.is_empty()
                || !port.bytes().all(|byte| byte.is_ascii_digit())
                || !port.parse::<u16>().is_ok_and(|p| p > 0)
            {
                return Err(ProviderConfigError::InvalidBaseUrlCharacter);
            }
        }
        return Ok(());
    }
    let mut parts = authority.split(':');
    let host = parts.next().unwrap_or("");
    if host.is_empty() {
        return Err(ProviderConfigError::MissingBaseUrlHost);
    }
    if let Some(port) = parts.next()
        && (parts.next().is_some()
            || port.is_empty()
            || !port.bytes().all(|byte| byte.is_ascii_digit())
            || !port.parse::<u16>().is_ok_and(|p| p > 0))
    {
        return Err(ProviderConfigError::InvalidBaseUrlCharacter);
    }
    Ok(())
}

fn validate_base_url_path(rest: &str) -> Result<(), ProviderConfigError> {
    let Some((_, raw_path)) = rest.split_once('/') else {
        return Ok(());
    };
    if raw_path.is_empty() {
        return Ok(());
    }
    if raw_path.starts_with('/') {
        return Err(ProviderConfigError::InvalidBaseUrlCharacter);
    }
    let lower_path = raw_path.to_ascii_lowercase();
    if lower_path.contains("%2f") || lower_path.contains("%5c") || lower_path.contains("%2e") {
        return Err(ProviderConfigError::InvalidBaseUrlCharacter);
    }
    let check_path = raw_path.strip_suffix('/').unwrap_or(raw_path);
    for segment in check_path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(ProviderConfigError::InvalidBaseUrlCharacter);
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NormalizedBaseUrl(String);

impl NormalizedBaseUrl {
    pub fn parse(raw: &str) -> Result<Self, ProviderConfigError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(ProviderConfigError::EmptyBaseUrl);
        }
        let rest = if let Some(after_https) = trimmed.strip_prefix("https://") {
            after_https
        } else if let Some(after_http) = trimmed.strip_prefix("http://") {
            after_http
        } else {
            return Err(ProviderConfigError::UnsupportedBaseUrlScheme);
        };
        if trimmed
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
            || rest.contains('\\')
        {
            return Err(ProviderConfigError::InvalidBaseUrlCharacter);
        }
        if rest.contains('?') || rest.contains('#') {
            return Err(ProviderConfigError::BaseUrlContainsQueryOrFragment);
        }
        let authority = rest.split('/').next().unwrap_or("");
        validate_authority(authority)?;
        validate_base_url_path(rest)?;
        let normalized = trimmed.strip_suffix('/').unwrap_or(trimmed).to_owned();
        Ok(Self(normalized))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for NormalizedBaseUrl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

const RESERVED_HEADER_NAMES: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "x-api-key",
    "api-key",
    "cookie",
    "set-cookie",
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "te",
    "trailer",
    "upgrade",
    "keep-alive",
    "proxy-connection",
    "accept",
    "content-type",
    "user-agent",
    "forwarded",
];

fn is_forbidden_header_name(name: &str) -> bool {
    RESERVED_HEADER_NAMES
        .iter()
        .any(|reserved| name.eq_ignore_ascii_case(reserved))
        || name
            .get(..12)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("x-forwarded-"))
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ProviderHeader {
    name: String,
    value: String,
}

impl fmt::Debug for ProviderHeader {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderHeader")
            .field("name", &self.name)
            .field("value", &"[REDACTED]")
            .finish()
    }
}

impl ProviderHeader {
    pub fn try_new(
        name: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<Self, ProviderConfigError> {
        let name = name.into();
        let trimmed_name = name.trim();
        if trimmed_name.is_empty() {
            return Err(ProviderConfigError::EmptyHeaderName);
        }
        if !trimmed_name
            .bytes()
            .all(|byte| matches!(byte, b'!' | b'#'..=b'\'' | b'*' | b'+' | b'-' | b'.' | b'^'..=b'`' | b'|' | b'~' | b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z'))
        {
            return Err(ProviderConfigError::InvalidHeaderName {
                name: trimmed_name.to_owned(),
            });
        }
        if is_forbidden_header_name(trimmed_name) {
            return Err(ProviderConfigError::ReservedHeaderName {
                name: trimmed_name.to_owned(),
            });
        }
        let value = value.into();
        if value.bytes().any(|byte| byte < 0x20 || byte == 0x7F) {
            return Err(ProviderConfigError::InvalidHeaderValue {
                name: trimmed_name.to_owned(),
            });
        }
        Ok(Self {
            name: trimmed_name.to_owned(),
            value,
        })
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub fn value(&self) -> &str {
        &self.value
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderInstanceConfig {
    pub base_url: NormalizedBaseUrl,
    pub custom_headers: Vec<ProviderHeader>,
    pub default_wire_format: Option<WireFormat>,
    pub declared_capabilities: Option<DeclaredCapabilities>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderInstanceRecord {
    pub id: ProviderInstanceId,
    pub kind: ProviderKind,
    pub display_name: String,
    pub enabled: bool,
    pub config: ProviderInstanceConfig,
    pub has_api_key: bool,
    pub api_key_preview: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewProviderInstance {
    pub id: ProviderInstanceId,
    pub kind: ProviderKind,
    pub display_name: String,
    pub enabled: bool,
    pub config: ProviderInstanceConfig,
    pub api_key: Option<SecretString>,
}

pub trait ProviderInstanceStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    fn list_provider_instances(&self) -> Result<Vec<ProviderInstanceRecord>, Self::Error>;

    fn get_provider_instance(
        &self,
        id: &ProviderInstanceId,
    ) -> Result<Option<ProviderInstanceRecord>, Self::Error>;

    fn upsert_provider_instance(
        &self,
        instance: &NewProviderInstance,
    ) -> Result<ProviderInstanceRecord, Self::Error>;

    fn delete_provider_instance(&self, id: &ProviderInstanceId) -> Result<bool, Self::Error>;

    fn get_provider_instance_secret(
        &self,
        id: &ProviderInstanceId,
    ) -> Result<Option<SecretString>, Self::Error>;

    fn set_provider_instance_secret(
        &self,
        id: &ProviderInstanceId,
        secret: Option<&SecretString>,
    ) -> Result<bool, Self::Error>;
}
