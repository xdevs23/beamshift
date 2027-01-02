// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::str::FromStr;

use beamshift_core::llm::{NormalizedBaseUrl, ProviderHeader};
use serde::{Deserialize, Serialize};

use crate::error::{LlmError, RequestValidationError};

const MAX_PROVIDER_SLUG_LEN: usize = 128;
const MAX_ROUTING_SLUGS: usize = 64;
const MAX_REFERER_LEN: usize = 256;
const MAX_TITLE_LEN: usize = 128;
const MIN_GENERIC_SK_TOKEN_LEN: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutingPolicyParseError {
    pub raw: String,
}

impl fmt::Display for RoutingPolicyParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown routing policy value: {}", self.raw)
    }
}

impl Error for RoutingPolicyParseError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataCollectionPolicy {
    Allow,
    Deny,
}

impl DataCollectionPolicy {
    pub const ALL: &'static [Self] = &[Self::Allow, Self::Deny];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
        }
    }
}

impl fmt::Display for DataCollectionPolicy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for DataCollectionPolicy {
    type Err = RoutingPolicyParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "allow" => Ok(Self::Allow),
            "deny" => Ok(Self::Deny),
            _ => Err(RoutingPolicyParseError {
                raw: raw.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderRoutingSort {
    Price,
    Throughput,
    Latency,
}

impl ProviderRoutingSort {
    pub const ALL: &'static [Self] = &[Self::Price, Self::Throughput, Self::Latency];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Price => "price",
            Self::Throughput => "throughput",
            Self::Latency => "latency",
        }
    }
}

impl fmt::Display for ProviderRoutingSort {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for ProviderRoutingSort {
    type Err = RoutingPolicyParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "price" => Ok(Self::Price),
            "throughput" => Ok(Self::Throughput),
            "latency" => Ok(Self::Latency),
            _ => Err(RoutingPolicyParseError {
                raw: raw.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderRoutingPreferences {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub order: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub only: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignore: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_fallbacks: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_parameters: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_collection: Option<DataCollectionPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zdr: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<ProviderRoutingSort>,
}

impl ProviderRoutingPreferences {
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.order.is_empty()
            && self.only.is_empty()
            && self.ignore.is_empty()
            && self.allow_fallbacks.is_none()
            && self.require_parameters.is_none()
            && self.data_collection.is_none()
            && self.zdr.is_none()
            && self.sort.is_none()
    }

    #[must_use]
    pub const fn enforces_strict_privacy(&self) -> bool {
        matches!(self.zdr, Some(true))
            || matches!(self.data_collection, Some(DataCollectionPolicy::Deny))
    }

    #[must_use]
    pub fn merge_with_instance_defaults(instance: &Self, request: &Self) -> Self {
        let order = if request.order.is_empty() {
            instance.order.clone()
        } else {
            request.order.clone()
        };

        let only = if instance.only.is_empty() {
            request.only.clone()
        } else if request.only.is_empty() {
            instance.only.clone()
        } else {
            let mut narrowed = Vec::new();
            for slug in &request.only {
                if instance.only.contains(slug) && !narrowed.contains(slug) {
                    narrowed.push(slug.clone());
                }
            }
            if narrowed.is_empty() {
                instance.only.clone()
            } else {
                narrowed
            }
        };

        let mut ignore = instance.ignore.clone();
        for slug in &request.ignore {
            if !ignore.contains(slug) {
                ignore.push(slug.clone());
            }
        }

        let allow_fallbacks = if instance.allow_fallbacks == Some(false) {
            Some(false)
        } else {
            request.allow_fallbacks.or(instance.allow_fallbacks)
        };

        let require_parameters = if instance.require_parameters == Some(true) {
            Some(true)
        } else {
            request.require_parameters.or(instance.require_parameters)
        };

        let data_collection = if instance.data_collection == Some(DataCollectionPolicy::Deny) {
            Some(DataCollectionPolicy::Deny)
        } else {
            request.data_collection.or(instance.data_collection)
        };

        let zdr = if instance.zdr == Some(true) {
            Some(true)
        } else {
            request.zdr.or(instance.zdr)
        };

        let sort = request.sort.or(instance.sort);

        Self {
            order,
            only,
            ignore,
            allow_fallbacks,
            require_parameters,
            data_collection,
            zdr,
            sort,
        }
    }

    pub fn validate(&self) -> Result<(), LlmError> {
        validate_slug_list(&self.order)?;
        validate_slug_list(&self.only)?;
        validate_slug_list(&self.ignore)?;
        Ok(())
    }
}

fn validate_slug_list(slugs: &[String]) -> Result<(), LlmError> {
    if slugs.len() > MAX_ROUTING_SLUGS {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidProviderRoutingSlug,
        });
    }
    for slug in slugs {
        if slug.is_empty()
            || slug.len() > MAX_PROVIDER_SLUG_LEN
            || slug.trim() != slug
            || slug.chars().any(char::is_control)
        {
            return Err(LlmError::InvalidRequest {
                reason: RequestValidationError::InvalidProviderRoutingSlug,
            });
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenRouterAttribution {
    pub http_referer: Option<String>,
    pub title: Option<String>,
}

impl OpenRouterAttribution {
    #[must_use]
    pub fn new(http_referer: Option<String>, title: Option<String>) -> Self {
        Self {
            http_referer,
            title,
        }
    }

    pub fn to_headers(&self) -> Result<Vec<ProviderHeader>, LlmError> {
        let mut headers = Vec::new();
        if let Some(ref raw_referer) = self.http_referer {
            let referer = validate_http_referer(raw_referer)?;
            let header = ProviderHeader::try_new("HTTP-Referer", referer).map_err(|_| {
                LlmError::InvalidRequest {
                    reason: RequestValidationError::InvalidAttributionHeader {
                        name: "HTTP-Referer",
                        reason: "rejected by header validation",
                    },
                }
            })?;
            headers.push(header);
        }
        if let Some(ref raw_title) = self.title {
            let title = validate_title(raw_title)?;
            let header = ProviderHeader::try_new("X-Title", title).map_err(|_| {
                LlmError::InvalidRequest {
                    reason: RequestValidationError::InvalidAttributionHeader {
                        name: "X-Title",
                        reason: "rejected by header validation",
                    },
                }
            })?;
            headers.push(header);
        }
        Ok(headers)
    }
}

fn contains_secret_like_pattern(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    if lower.contains("bearer ") || lower.contains("bearer\t") || lower.contains("api_key=") {
        return true;
    }
    contains_sk_secret(&lower)
}

fn contains_sk_secret(lower: &str) -> bool {
    let bytes = lower.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    while i + 3 < len {
        if &bytes[i..i + 3] == b"sk-" && is_secret_token_boundary(bytes, i) {
            let mut end = i + 3;
            while end < len
                && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'-' | b'_' | b'.'))
            {
                end += 1;
            }
            let suffix = &lower[i + 3..end];
            let known_prefix = (suffix.starts_with("or-") && suffix.len() > 3)
                || (suffix.starts_with("proj-") && suffix.len() > 5)
                || (suffix.starts_with("ant-") && suffix.len() > 4)
                || (suffix.starts_with("live-") && suffix.len() > 5)
                || (suffix.starts_with("test-") && suffix.len() > 5);
            if known_prefix || suffix.len() >= MIN_GENERIC_SK_TOKEN_LEN {
                return true;
            }
            i = end;
            continue;
        }
        i += 1;
    }
    false
}

fn is_secret_token_boundary(bytes: &[u8], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = bytes[idx - 1];
    !(prev.is_ascii_alphanumeric() || prev == b'_' || prev == b'-')
}

fn contains_url_userinfo(value: &str) -> bool {
    let mut rest = value;
    while let Some(pos) = rest.find("://") {
        let after = &rest[pos + 3..];
        let authority_end = after
            .find(|ch: char| matches!(ch, '/' | '?' | '#') || ch.is_whitespace())
            .unwrap_or(after.len());
        if after[..authority_end].contains('@') {
            return true;
        }
        rest = &after[authority_end..];
    }
    false
}

fn contains_local_path_pattern(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    if lower.contains("file://")
        || lower.contains("/home/")
        || lower.contains("/users/")
        || lower.contains("/root/")
        || lower.contains("/tmp/")
        || lower.contains("/var/")
        || lower.contains("/etc/")
        || lower.contains("\\users\\")
    {
        return true;
    }
    let bytes = value.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i].is_ascii_alphabetic()
            && bytes[i + 1] == b':'
            && matches!(bytes[i + 2], b'\\' | b'/')
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
        {
            return true;
        }
        i += 1;
    }
    false
}

fn validate_http_referer(raw: &str) -> Result<String, LlmError> {
    if raw.is_empty() || raw.trim().is_empty() {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidAttributionHeader {
                name: "HTTP-Referer",
                reason: "must not be empty",
            },
        });
    }
    if raw.len() > MAX_REFERER_LEN {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidAttributionHeader {
                name: "HTTP-Referer",
                reason: "exceeds maximum length",
            },
        });
    }
    if raw.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidAttributionHeader {
                name: "HTTP-Referer",
                reason: "contains invalid characters",
            },
        });
    }
    if NormalizedBaseUrl::parse(raw).is_err() {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidAttributionHeader {
                name: "HTTP-Referer",
                reason: "must be a valid http or https URL without query, fragment, or userinfo",
            },
        });
    }
    if contains_url_userinfo(raw) {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidAttributionHeader {
                name: "HTTP-Referer",
                reason: "must not contain embedded URL credentials",
            },
        });
    }
    if contains_local_path_pattern(raw) {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidAttributionHeader {
                name: "HTTP-Referer",
                reason: "must not contain local path patterns",
            },
        });
    }
    if contains_secret_like_pattern(raw) {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidAttributionHeader {
                name: "HTTP-Referer",
                reason: "must not contain credential-like tokens",
            },
        });
    }
    Ok(raw.to_owned())
}

fn validate_title(raw: &str) -> Result<String, LlmError> {
    if raw.chars().any(char::is_control) {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidAttributionHeader {
                name: "X-Title",
                reason: "contains control characters",
            },
        });
    }
    if raw.len() > MAX_TITLE_LEN {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidAttributionHeader {
                name: "X-Title",
                reason: "exceeds maximum length",
            },
        });
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidAttributionHeader {
                name: "X-Title",
                reason: "must not be empty",
            },
        });
    }
    if contains_url_userinfo(trimmed)
        || contains_secret_like_pattern(trimmed)
        || contains_local_path_pattern(trimmed)
    {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidAttributionHeader {
                name: "X-Title",
                reason: "must not contain credentials or local paths",
            },
        });
    }
    Ok(trimmed.to_owned())
}
