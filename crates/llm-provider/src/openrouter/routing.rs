// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::str::FromStr;

use beamshift_core::llm::ProviderHeader;
use serde::{Deserialize, Serialize};

use crate::error::{LlmError, RequestValidationError};

const MAX_PROVIDER_SLUG_LEN: usize = 128;
const MAX_ROUTING_SLUGS: usize = 64;
const MAX_REFERER_LEN: usize = 256;
const MAX_TITLE_LEN: usize = 128;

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
        let trimmed = slug.trim();
        if trimmed.is_empty()
            || trimmed.len() > MAX_PROVIDER_SLUG_LEN
            || trimmed.chars().any(char::is_control)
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
    lower.contains("bearer ") || lower.contains("sk-") || lower.contains("api_key=")
}

fn contains_local_path_pattern(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    if lower.starts_with("file://")
        || lower.starts_with("/home/")
        || lower.starts_with("/users/")
        || lower.starts_with("/root/")
        || lower.starts_with("/tmp/")
        || lower.starts_with("/var/")
        || lower.starts_with("/etc/")
        || lower.contains("\\users\\")
    {
        return true;
    }
    let bytes = value.as_bytes();
    bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\'
}

fn validate_http_referer(raw: &str) -> Result<String, LlmError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidAttributionHeader {
                name: "HTTP-Referer",
                reason: "must not be empty",
            },
        });
    }
    if trimmed.len() > MAX_REFERER_LEN {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidAttributionHeader {
                name: "HTTP-Referer",
                reason: "exceeds maximum length",
            },
        });
    }
    let Some(rest) = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
    else {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidAttributionHeader {
                name: "HTTP-Referer",
                reason: "must use http or https URL",
            },
        });
    };
    if trimmed
        .chars()
        .any(|ch| ch.is_control() || ch.is_whitespace())
        || rest.contains('\\')
    {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidAttributionHeader {
                name: "HTTP-Referer",
                reason: "contains invalid characters",
            },
        });
    }
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidAttributionHeader {
                name: "HTTP-Referer",
                reason: "invalid authority or embedded credentials",
            },
        });
    }
    if contains_secret_like_pattern(trimmed) {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidAttributionHeader {
                name: "HTTP-Referer",
                reason: "must not contain credential-like tokens",
            },
        });
    }
    Ok(trimmed.to_owned())
}

fn validate_title(raw: &str) -> Result<String, LlmError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidAttributionHeader {
                name: "X-Title",
                reason: "must not be empty",
            },
        });
    }
    if trimmed.len() > MAX_TITLE_LEN {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidAttributionHeader {
                name: "X-Title",
                reason: "exceeds maximum length",
            },
        });
    }
    if trimmed.chars().any(char::is_control) {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidAttributionHeader {
                name: "X-Title",
                reason: "contains control characters",
            },
        });
    }
    if contains_secret_like_pattern(trimmed) || contains_local_path_pattern(trimmed) {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidAttributionHeader {
                name: "X-Title",
                reason: "must not contain credentials or local paths",
            },
        });
    }
    Ok(trimmed.to_owned())
}
