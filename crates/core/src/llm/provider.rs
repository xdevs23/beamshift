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
        if count <= 4 {
            return String::from("****");
        }
        if count <= 8 {
            let mut preview = String::new();
            if let Some(first) = self.0.chars().next() {
                preview.push(first);
            }
            preview.push_str("****");
            if let Some(last) = self.0.chars().last() {
                preview.push(last);
            }
            return preview;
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
    UnsupportedBaseUrlScheme { url: String },
    InvalidBaseUrlCharacter { url: String },
    EmptyHeaderName,
    InvalidHeaderName { name: String },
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
            Self::UnsupportedBaseUrlScheme { url } => {
                write!(formatter, "provider base URL must use http or https: {url}")
            }
            Self::InvalidBaseUrlCharacter { url } => {
                write!(
                    formatter,
                    "provider base URL contains invalid characters: {url}"
                )
            }
            Self::EmptyHeaderName => formatter.write_str("provider header name must not be empty"),
            Self::InvalidHeaderName { name } => {
                write!(formatter, "invalid provider header name: {name}")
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
            return Err(ProviderConfigError::UnsupportedBaseUrlScheme {
                url: trimmed.to_owned(),
            });
        };
        if rest.is_empty()
            || trimmed
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control())
        {
            return Err(ProviderConfigError::InvalidBaseUrlCharacter {
                url: trimmed.to_owned(),
            });
        }
        let normalized = trimmed.trim_end_matches('/').to_owned();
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

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProviderHeader {
    name: String,
    value: String,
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
        let value = value.into();
        if value
            .bytes()
            .any(|byte| byte == b'\r' || byte == b'\n' || byte == 0)
        {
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
