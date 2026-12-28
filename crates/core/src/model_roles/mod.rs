// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::error::Error;
use std::fmt;
use std::str::FromStr;

use beamshift_contracts::normalize_custom_model_slug;

use crate::HarnessId;
use crate::ledger::ReasoningEffort;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModelRole {
    SessionOrchestrator,
    Implementer,
    CodeReviewer,
    Designer,
    Copywriter,
    QuickMechanical,
    TitleGeneration,
}

impl ModelRole {
    pub const ALL: [Self; 7] = [
        Self::SessionOrchestrator,
        Self::Implementer,
        Self::CodeReviewer,
        Self::Designer,
        Self::Copywriter,
        Self::QuickMechanical,
        Self::TitleGeneration,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SessionOrchestrator => "session_orchestrator",
            Self::Implementer => "implementer",
            Self::CodeReviewer => "code_reviewer",
            Self::Designer => "designer",
            Self::Copywriter => "copywriter",
            Self::QuickMechanical => "quick_mechanical",
            Self::TitleGeneration => "title_generation",
        }
    }

    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::SessionOrchestrator => "Session / Orchestrator",
            Self::Implementer => "Implementer",
            Self::CodeReviewer => "Code Reviewer",
            Self::Designer => "Designer",
            Self::Copywriter => "Copywriter",
            Self::QuickMechanical => "Quick / Mechanical",
            Self::TitleGeneration => "Title generation",
        }
    }

    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::SessionOrchestrator => "Main conversation, architecture and delegation",
            Self::Implementer => "Scoped coding tasks in isolated worktrees",
            Self::CodeReviewer => "Parallel read-only code_review lenses",
            Self::Designer => "Visual design drafts and UI layout",
            Self::Copywriter => "Product and marketing text",
            Self::QuickMechanical => "Small targeted edits and mechanical fixes",
            Self::TitleGeneration => "Automatic and regenerated chat titles",
        }
    }

    #[must_use]
    pub const fn allows_same_as_conversation(self) -> bool {
        !matches!(self, Self::SessionOrchestrator)
    }

    #[must_use]
    pub const fn prefers_lowest_effort(self) -> bool {
        matches!(self, Self::QuickMechanical | Self::TitleGeneration)
    }
}

impl fmt::Display for ModelRole {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidModelRole {
    raw: String,
}

impl fmt::Display for InvalidModelRole {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown model role: {}", self.raw)
    }
}

impl Error for InvalidModelRole {}

impl FromStr for ModelRole {
    type Err = InvalidModelRole;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "session_orchestrator" => Ok(Self::SessionOrchestrator),
            "implementer" => Ok(Self::Implementer),
            "code_reviewer" => Ok(Self::CodeReviewer),
            "designer" => Ok(Self::Designer),
            "copywriter" => Ok(Self::Copywriter),
            "quick_mechanical" => Ok(Self::QuickMechanical),
            "title_generation" => Ok(Self::TitleGeneration),
            other => Err(InvalidModelRole {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RoleModelEntry {
    SameAsConversation,
    Specific {
        harness: HarnessId,
        model_id: String,
        reasoning_effort: ReasoningEffort,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRoleDefault {
    pub role: ModelRole,
    pub entries: Vec<RoleModelEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelRoleValidationError {
    EmptyEntries { role: ModelRole },
    SameAsConversationDisallowed { role: ModelRole },
    DuplicateEntry { role: ModelRole },
    InvalidModelId { role: ModelRole },
}

impl fmt::Display for ModelRoleValidationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyEntries { role } => {
                write!(
                    formatter,
                    "role {} must define at least one model entry",
                    role.as_str()
                )
            }
            Self::SameAsConversationDisallowed { role } => {
                write!(
                    formatter,
                    "role {} cannot use same_as_conversation",
                    role.as_str()
                )
            }
            Self::DuplicateEntry { role } => {
                write!(
                    formatter,
                    "role {} contains duplicate model entries",
                    role.as_str()
                )
            }
            Self::InvalidModelId { role } => {
                write!(
                    formatter,
                    "role {} contains an invalid model identifier",
                    role.as_str()
                )
            }
        }
    }
}

impl Error for ModelRoleValidationError {}

pub fn validate_role_entries(
    role: ModelRole,
    entries: &[RoleModelEntry],
) -> Result<Vec<RoleModelEntry>, ModelRoleValidationError> {
    if entries.is_empty() {
        return Err(ModelRoleValidationError::EmptyEntries { role });
    }
    let mut normalized = Vec::with_capacity(entries.len());
    let mut seen_same = false;
    let mut seen_specific: HashSet<(HarnessId, String)> = HashSet::with_capacity(entries.len());

    for entry in entries {
        match entry {
            RoleModelEntry::SameAsConversation => {
                if !role.allows_same_as_conversation() {
                    return Err(ModelRoleValidationError::SameAsConversationDisallowed { role });
                }
                if seen_same {
                    return Err(ModelRoleValidationError::DuplicateEntry { role });
                }
                seen_same = true;
                normalized.push(RoleModelEntry::SameAsConversation);
            }
            RoleModelEntry::Specific {
                harness,
                model_id,
                reasoning_effort,
            } => {
                let Some(slug) = normalize_custom_model_slug(model_id) else {
                    return Err(ModelRoleValidationError::InvalidModelId { role });
                };
                let key = (harness.clone(), slug.to_owned());
                if !seen_specific.insert(key.clone()) {
                    return Err(ModelRoleValidationError::DuplicateEntry { role });
                }
                normalized.push(RoleModelEntry::Specific {
                    harness: key.0,
                    model_id: key.1,
                    reasoning_effort: *reasoning_effort,
                });
            }
        }
    }
    Ok(normalized)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackFailureClass {
    UnrecoverableFallbackable,
    TransientNoFallback,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleExecutionFailureKind<'a> {
    HarnessConsentDisabled,
    ModelDisallowedByAllowlist,
    ModelNotAvailableInCatalog,
    HarnessAuthRequired,
    HarnessUnavailable,
    ProviderErrorMessage(&'a str),
    VmNotWarm,
    Cancelled,
    ConnectionClosed,
    EmptyOrInvalidOutput,
    InternalInfrastructure,
}

#[must_use]
pub fn classify_role_execution_failure(kind: RoleExecutionFailureKind<'_>) -> FallbackFailureClass {
    match kind {
        RoleExecutionFailureKind::HarnessConsentDisabled
        | RoleExecutionFailureKind::ModelDisallowedByAllowlist
        | RoleExecutionFailureKind::ModelNotAvailableInCatalog
        | RoleExecutionFailureKind::HarnessAuthRequired
        | RoleExecutionFailureKind::HarnessUnavailable => {
            FallbackFailureClass::UnrecoverableFallbackable
        }
        RoleExecutionFailureKind::ProviderErrorMessage(message) => {
            classify_provider_error_message(message)
        }
        RoleExecutionFailureKind::VmNotWarm
        | RoleExecutionFailureKind::Cancelled
        | RoleExecutionFailureKind::ConnectionClosed
        | RoleExecutionFailureKind::EmptyOrInvalidOutput
        | RoleExecutionFailureKind::InternalInfrastructure => {
            FallbackFailureClass::TransientNoFallback
        }
    }
}

const PERMANENT_MODEL_PHRASES: &[&str] = &[
    "model has been retired",
    "model is retired",
    "permanently retired",
    "model has been deprecated",
    "deprecated and no longer available",
    "unsupported model",
    "model not supported",
    "model_not_supported",
    "unknown model",
    "invalid model",
];

const TRANSIENT_PHRASES: &[&str] = &[
    "rate limit",
    "rate_limit",
    "ratelimit",
    "too many requests",
    "retry-after",
    "retry after",
    "try again later",
    "temporarily unavailable",
    "temporarily overloaded",
    "service unavailable",
    "bad gateway",
    "gateway timeout",
    "internal server error",
    "server error",
    "overloaded",
    "high demand",
    "over capacity",
    "at capacity",
    "timed out",
    "timeout",
    "econnreset",
    "econnrefused",
    "etimedout",
    "ehostunreach",
    "enetunreach",
    "eai_again",
    "connection reset",
    "connection refused",
    "connection aborted",
    "connection closed",
    "broken pipe",
    "socket hang up",
    "unexpected eof",
    "network error",
    "network blip",
    "dns lookup",
    "dns resolution",
    "dns error",
    "intermittent",
    "transient",
];

const TRANSIENT_STATUS_CODES: &[&str] = &["404", "408", "429", "500", "502", "503", "504", "529"];

const UNRECOVERABLE_PHRASES: &[&str] = &[
    "cyber safeguard",
    "safety safeguard",
    "cybersecurity policy",
    "safety policy",
    "usage policy",
    "content policy",
    "policy violation",
    "blocked by safety",
    "refused for safety",
    "prohibited_content",
    "safety_block",
    "account suspended",
    "access denied by policy",
    "missing subscription",
    "no active subscription",
    "subscription required",
    "subscription expired",
    "upgrade your plan",
    "plan does not include",
    "does not have access to",
    "do not have access to",
    "not entitled",
    "no entitlement",
    "missing entitlement",
    "license required",
    "billing required",
    "billing error",
    "billing disabled",
    "payment required",
    "credit balance is too low",
    "insufficient credits",
    "out of credits",
    "unauthenticated",
    "failed to authenticate",
    "authentication failed",
    "authentication required",
    "auth_required",
    "oauth session expired",
    "session expired",
    "token expired",
    "not logged in",
    "not signed in",
    "login required",
    "invalid api key",
    "invalid_api_key",
    "api key is invalid",
    "api key not valid",
    "missing api key",
    "no api key",
    "credentials revoked",
    "token revoked",
    "unauthorized",
    "permission_denied",
    "permission denied",
    "harness consent",
    "requires consent",
    "model is disabled",
];

const UNRECOVERABLE_STATUS_CODES: &[&str] = &["401", "402", "403"];

#[must_use]
pub fn classify_provider_error_message(message: &str) -> FallbackFailureClass {
    let lower = message.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return FallbackFailureClass::TransientNoFallback;
    }
    if PERMANENT_MODEL_PHRASES
        .iter()
        .any(|phrase| lower.contains(phrase))
    {
        return FallbackFailureClass::UnrecoverableFallbackable;
    }
    if contains_http_status_code(&lower, TRANSIENT_STATUS_CODES)
        || TRANSIENT_PHRASES
            .iter()
            .any(|phrase| lower.contains(phrase))
    {
        return FallbackFailureClass::TransientNoFallback;
    }
    if contains_http_status_code(&lower, UNRECOVERABLE_STATUS_CODES)
        || UNRECOVERABLE_PHRASES
            .iter()
            .any(|phrase| lower.contains(phrase))
    {
        return FallbackFailureClass::UnrecoverableFallbackable;
    }
    FallbackFailureClass::TransientNoFallback
}

const HTTP_STATUS_PREFIXES: &[&str] = &[
    "http ",
    "http/",
    "status ",
    "status: ",
    "status:",
    "status=",
    "code ",
    "code: ",
    "code:",
    "code=",
    "error ",
    "error: ",
    "returned ",
    "(",
    "[",
];

fn contains_http_status_code(lower: &str, codes: &[&str]) -> bool {
    for code in codes {
        if has_code_boundary(lower, 0, code) {
            return true;
        }
        let mut search_start = 0;
        while let Some(rel_idx) = lower[search_start..].find(code) {
            let idx = search_start + rel_idx;
            if has_code_boundary(lower, idx, code) {
                let before = &lower[..idx];
                if HTTP_STATUS_PREFIXES
                    .iter()
                    .any(|prefix| before.ends_with(prefix))
                {
                    return true;
                }
            }
            search_start = idx + code.len();
        }
    }
    false
}

fn has_code_boundary(text: &str, idx: usize, code: &str) -> bool {
    if !text[idx..].starts_with(code) {
        return false;
    }
    let before_ok = idx == 0
        || text[..idx]
            .chars()
            .next_back()
            .is_some_and(|ch| !ch.is_ascii_alphanumeric());
    let after_idx = idx + code.len();
    let after_ok = after_idx == text.len()
        || text[after_idx..]
            .chars()
            .next()
            .is_some_and(|ch| !ch.is_ascii_alphanumeric());
    before_ok && after_ok
}

pub trait ModelRolesStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    fn list_model_role_defaults(&self) -> Result<Vec<ModelRoleDefault>, Self::Error>;

    fn get_model_role_default(
        &self,
        role: ModelRole,
    ) -> Result<Option<Vec<RoleModelEntry>>, Self::Error>;

    fn set_model_role_default(
        &self,
        role: ModelRole,
        entries: &[RoleModelEntry],
    ) -> Result<(), Self::Error>;
}

#[cfg(test)]
mod tests;
