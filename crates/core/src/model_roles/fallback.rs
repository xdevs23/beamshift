// SPDX-License-Identifier: AGPL-3.0-only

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
    "cybersecurity safeguard",
    "safety safeguard",
    "safeguard policy",
    "safeguard triggered",
    "blocked by safeguard",
    "blocked by a safeguard",
    "cybersecurity policy",
    "safety policy",
    "usage policy",
    "usage policies",
    "acceptable use policy",
    "content policy",
    "content_policy",
    "content filtering",
    "content filter",
    "content_filter",
    "policy violation",
    "policy_violation",
    "safety filter",
    "safety system",
    "safety refusal",
    "blocked by safety",
    "blocked due to safety",
    "refused for safety",
    "refused by safety",
    "disallowed content",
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
