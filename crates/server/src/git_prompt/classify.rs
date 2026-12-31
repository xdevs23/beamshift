// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::GitPromptKind;

use crate::session_git::redact_url_credentials;

#[must_use]
pub(crate) fn sanitize_prompt_text(raw: &str) -> String {
    let redacted = redact_url_credentials(raw);
    redacted.trim().to_owned()
}

#[must_use]
pub(crate) fn classify_prompt(raw_prompt: &str, ssh_askpass_prompt: Option<&str>) -> GitPromptKind {
    let prompt = sanitize_prompt_text(raw_prompt);
    let lower = prompt.to_ascii_lowercase();
    let askpass_mode = ssh_askpass_prompt
        .map(str::trim)
        .filter(|value| !value.is_empty());

    if askpass_mode.is_some_and(|mode| mode.eq_ignore_ascii_case("none")) {
        return GitPromptKind::Notice;
    }

    if is_host_key_prompt(&lower) {
        let (key_type, fingerprint) = parse_host_key_fingerprint(&prompt);
        return GitPromptKind::HostKeyConfirm {
            host: parse_authenticity_host(&prompt),
            key_type,
            fingerprint,
        };
    }

    if askpass_mode.is_some_and(|mode| mode.eq_ignore_ascii_case("confirm"))
        || is_generic_confirm_prompt(&lower)
    {
        return GitPromptKind::Confirm;
    }

    if is_username_prompt(&lower) {
        return GitPromptKind::Text;
    }

    if is_secret_prompt(&lower) {
        return GitPromptKind::Secret;
    }

    GitPromptKind::Secret
}

fn is_host_key_prompt(lower: &str) -> bool {
    lower.contains("authenticity of host")
        || lower.contains("key fingerprint is")
        || lower.contains("(yes/no/[fingerprint])")
}

fn is_generic_confirm_prompt(lower: &str) -> bool {
    lower.contains("(yes/no)")
        || lower.contains("(y/n)")
        || lower.contains("are you sure you want to continue")
}

fn is_secret_prompt(lower: &str) -> bool {
    const SECRET_MARKERS: &[&str] = &[
        "passphrase",
        "password",
        "passcode",
        "token",
        "secret",
        "pin",
        "otp",
        "one-time",
        "verification code",
        "2fa",
        "security key",
        "fido",
        "private key",
    ];
    SECRET_MARKERS.iter().any(|marker| lower.contains(marker))
}

fn is_username_prompt(lower: &str) -> bool {
    lower.starts_with("username")
        || lower.starts_with("user:")
        || lower.starts_with("user ")
        || lower.starts_with("login")
        || lower.contains("username for ")
}

fn parse_authenticity_host(prompt: &str) -> Option<String> {
    let lower = prompt.to_ascii_lowercase();
    let needle = "authenticity of host '";
    let start = lower.find(needle)? + needle.len();
    let rest = prompt.get(start..)?;
    let end = rest.find('\'')?;
    let host = rest[..end].trim();
    (!host.is_empty()).then(|| host.to_owned())
}

fn parse_host_key_fingerprint(prompt: &str) -> (Option<String>, Option<String>) {
    let marker = " key fingerprint is";
    for line in prompt.lines() {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        let Some(idx) = lower.find(marker) else {
            continue;
        };
        let prefix = trimmed[..idx].trim();
        let key_type = prefix
            .split_whitespace()
            .last()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let after = trimmed[idx + marker.len()..].trim_start();
        let after_colon = after.strip_prefix(':').map_or(after, str::trim_start);
        let fingerprint = after_colon
            .split_whitespace()
            .next()
            .map(|token| token.trim_end_matches('.'))
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        if key_type.is_some() || fingerprint.is_some() {
            return (key_type, fingerprint);
        }
    }
    (None, None)
}
