// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;
use std::fmt;

use beamshift_contracts::{ReasoningEffortLevel, is_placeholder_model_id};
use serde::{Deserialize, Serialize};

use crate::effort::parse_effort_token;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CanonicalModelSlug(String);

impl CanonicalModelSlug {
    #[must_use]
    pub fn new(slug: impl Into<String>) -> Self {
        Self(slug.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[must_use]
    pub fn into_string(self) -> String {
        self.0
    }
}

impl AsRef<str> for CanonicalModelSlug {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for CanonicalModelSlug {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct HarnessModelAlias {
    pub wire_alias: String,
    pub resolved_model_id: String,
}

pub fn record_model_alias(
    aliases: &mut BTreeMap<String, String>,
    wire_alias: &str,
    resolved_model_id: &str,
) {
    let normalized_alias = normalize_wire_model_id(wire_alias);
    let trimmed_resolved = resolved_model_id.trim();
    if normalized_alias.is_empty()
        || trimmed_resolved.is_empty()
        || is_placeholder_model_id(&normalized_alias)
        || is_placeholder_model_id(trimmed_resolved)
    {
        return;
    }
    if normalized_alias == normalize_wire_model_id(trimmed_resolved) {
        return;
    }
    drop(aliases.insert(normalized_alias, trimmed_resolved.to_owned()));
}

#[must_use]
pub fn finalize_model_aliases(aliases: BTreeMap<String, String>) -> Vec<HarnessModelAlias> {
    aliases
        .into_iter()
        .map(|(wire_alias, resolved_model_id)| HarnessModelAlias {
            wire_alias,
            resolved_model_id,
        })
        .collect()
}

#[must_use]
pub fn normalize_wire_model_id(wire_model_id: &str) -> String {
    wire_model_id.trim().to_ascii_lowercase()
}

#[must_use]
pub fn strip_context_window_suffix(id: &str) -> &str {
    let Some(open) = id.rfind('[') else {
        return id;
    };
    if !id.ends_with(']') || open == 0 {
        return id;
    }
    let inner = &id[open + 1..id.len() - 1];
    if !inner.is_empty() && inner.bytes().all(|b| b.is_ascii_alphanumeric()) {
        &id[..open]
    } else {
        id
    }
}

#[must_use]
pub fn strip_colon_effort_suffix(id: &str) -> &str {
    if let Some((head, tail)) = id.rsplit_once(':')
        && !head.is_empty()
        && parse_effort_token(tail).is_some()
    {
        return head;
    }
    id
}

#[must_use]
pub fn split_trailing_effort_suffix(id: &str) -> (&str, Option<ReasoningEffortLevel>) {
    for sep in [':', '/', '-'] {
        if let Some((head, tail)) = id.rsplit_once(sep)
            && !head.is_empty()
            && let Some(effort) = parse_effort_token(tail)
        {
            return (head, Some(effort));
        }
    }
    (id, None)
}

#[must_use]
pub fn strip_provider_prefix(id: &str) -> &str {
    match id.rsplit_once('/') {
        Some((_, leaf)) if !leaf.is_empty() => leaf,
        _ => id,
    }
}

#[must_use]
pub fn normalize_claude_slug_version(id: &str) -> String {
    if !id.starts_with("claude-") {
        return id.to_owned();
    }
    let bytes = id.as_bytes();
    let mut out = String::with_capacity(id.len());
    for (idx, ch) in id.char_indices() {
        let between_digits = ch == '.'
            && idx > 0
            && idx + 1 < bytes.len()
            && bytes[idx - 1].is_ascii_digit()
            && bytes[idx + 1].is_ascii_digit();
        if between_digits {
            out.push('-');
        } else {
            out.push(ch);
        }
    }
    out
}

#[must_use]
pub fn strip_claude_date_suffix(id: &str) -> &str {
    if !id.starts_with("claude-") {
        return id;
    }
    if let Some((head, tail)) = id.rsplit_once('-')
        && !head.is_empty()
        && tail.len() == 8
        && tail.starts_with("20")
        && tail.bytes().all(|b| b.is_ascii_digit())
    {
        return head;
    }
    id
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use beamshift_contracts::{ReasoningEffortLevel, is_placeholder_model_id};

    use super::{
        HarnessModelAlias, finalize_model_aliases, normalize_claude_slug_version,
        normalize_wire_model_id, record_model_alias, split_trailing_effort_suffix,
        strip_claude_date_suffix, strip_colon_effort_suffix, strip_context_window_suffix,
        strip_provider_prefix,
    };

    #[test]
    fn records_normalized_model_aliases_and_skips_blank_or_self_edges() {
        let mut map = BTreeMap::new();
        record_model_alias(&mut map, "  Default ", " model-v2 ");
        record_model_alias(&mut map, "alias-a", "model-v1");
        record_model_alias(&mut map, "ALIAS-A", "model-v2");
        record_model_alias(&mut map, "same-id", "SAME-ID");
        record_model_alias(&mut map, "   ", "model-v2");
        record_model_alias(&mut map, "blank-target", "   ");
        record_model_alias(&mut map, "alias-a", "<synthetic>");
        record_model_alias(&mut map, "<synthetic>", "model-v2");
        assert!(is_placeholder_model_id("<synthetic>"));
        assert!(!is_placeholder_model_id("model-v2"));

        let aliases = finalize_model_aliases(map);
        assert_eq!(
            aliases,
            vec![
                HarnessModelAlias {
                    wire_alias: String::from("alias-a"),
                    resolved_model_id: String::from("model-v2"),
                },
                HarnessModelAlias {
                    wire_alias: String::from("default"),
                    resolved_model_id: String::from("model-v2"),
                },
            ]
        );
    }

    #[test]
    fn normalizes_wire_ids_and_strips_context_and_provider_wrappers() {
        assert_eq!(
            normalize_wire_model_id("  Claude-Opus-5-5 "),
            "claude-opus-5-5"
        );
        assert_eq!(
            strip_context_window_suffix("claude-opus-5-5[1m]"),
            "claude-opus-5-5"
        );
        assert_eq!(
            strip_context_window_suffix("claude-opus-5-5"),
            "claude-opus-5-5"
        );
        assert_eq!(
            strip_provider_prefix("openrouter/anthropic/claude-opus-5.5"),
            "claude-opus-5.5"
        );
        assert_eq!(strip_provider_prefix("standalone"), "standalone");
    }

    #[test]
    fn splits_trailing_effort_suffixes_across_dash_colon_and_slash() {
        assert_eq!(
            split_trailing_effort_suffix("gemini-4-neon-high"),
            ("gemini-4-neon", Some(ReasoningEffortLevel::High))
        );
        assert_eq!(
            split_trailing_effort_suffix("gemini-4-neon/xhigh"),
            ("gemini-4-neon", Some(ReasoningEffortLevel::XHigh))
        );
        assert_eq!(
            split_trailing_effort_suffix("google/gemini-4-neon:medium"),
            ("google/gemini-4-neon", Some(ReasoningEffortLevel::Medium))
        );
        assert_eq!(
            split_trailing_effort_suffix("gemini-4-neon"),
            ("gemini-4-neon", None)
        );
        assert_eq!(strip_colon_effort_suffix("gpt-5:free"), "gpt-5:free");
        assert_eq!(
            strip_colon_effort_suffix("gemini-4-neon:high"),
            "gemini-4-neon"
        );
    }

    #[test]
    fn normalizes_claude_versions_and_date_suffixes_without_touching_other_families() {
        assert_eq!(
            normalize_claude_slug_version("claude-opus-5.5"),
            "claude-opus-5-5"
        );
        assert_eq!(normalize_claude_slug_version("gpt-5.4"), "gpt-5.4");
        assert_eq!(
            strip_claude_date_suffix("claude-opus-5-5-20270101"),
            "claude-opus-5-5"
        );
        assert_eq!(
            strip_claude_date_suffix("claude-opus-5-5"),
            "claude-opus-5-5"
        );
        assert_eq!(strip_claude_date_suffix("gpt-5-20270101"), "gpt-5-20270101");
    }
}
