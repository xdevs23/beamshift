// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;

use beamshift_contracts::HarnessId;
use beamshift_core::mcp_auth::McpPrincipal;
use beamshift_harness::{
    normalize_claude_slug_version, normalize_wire_model_id, strip_claude_date_suffix,
    strip_colon_effort_suffix, strip_context_window_suffix, strip_provider_prefix,
};

use crate::model_identity::ModelAliasIndex;
use crate::subagent_manager::SubagentManager;

pub(crate) async fn resolve_author_model(
    subagents: &SubagentManager,
    principal: &McpPrincipal,
    aliases: &ModelAliasIndex,
    explicit_author: Option<&str>,
    active_model: Option<&(HarnessId, String)>,
) -> Option<String> {
    if let Some(raw) = explicit_author {
        if let Ok(models) = subagents.list_models(principal).await
            && let Some(m) = models.into_iter().find(|e| {
                e.slug.as_str().eq_ignore_ascii_case(raw) || e.target.id.eq_ignore_ascii_case(raw)
            })
        {
            return Some(m.slug.into_string());
        }
        let active_harness = active_model.map(|(harness, _)| harness);
        if let Some(aliased) = resolve_explicit_alias(subagents, aliases, active_harness, raw) {
            return Some(aliased);
        }
        return Some(normalize_explicit_author_model(raw));
    }
    active_model.and_then(|(harness, wire)| {
        let slug = subagents.canonical_model_slug_with_aliases(aliases, harness, wire);
        (!slug.is_empty()).then(|| slug.into_string())
    })
}

fn resolve_explicit_alias(
    subagents: &SubagentManager,
    aliases: &ModelAliasIndex,
    active_harness: Option<&HarnessId>,
    raw: &str,
) -> Option<String> {
    let lowered = normalize_wire_model_id(raw);
    let without_suffix = strip_context_window_suffix(strip_colon_effort_suffix(&lowered));
    let mut candidates = vec![lowered.as_str()];
    if without_suffix != lowered {
        candidates.push(without_suffix);
    }
    if !lowered.starts_with('~') {
        let leaf = strip_provider_prefix(without_suffix);
        if !candidates.contains(&leaf) {
            candidates.push(leaf);
        }
    }
    for candidate in candidates {
        let harnesses = aliases.matching_harnesses(candidate);
        if harnesses.is_empty() {
            continue;
        }
        if let Some(preferred) = active_harness
            && harnesses.iter().any(|h| h == preferred)
        {
            let slug = subagents.canonical_model_slug_with_aliases(aliases, preferred, candidate);
            if !slug.is_empty() {
                return Some(slug.into_string());
            }
        }
        let resolved: BTreeSet<String> = harnesses
            .iter()
            .map(|harness| {
                subagents
                    .canonical_model_slug_with_aliases(aliases, harness, candidate)
                    .into_string()
            })
            .filter(|slug| !slug.is_empty())
            .collect();
        if resolved.len() == 1 {
            return resolved.into_iter().next();
        }
    }
    None
}

#[must_use]
pub(crate) fn normalize_explicit_author_model(raw: &str) -> String {
    let lowered = normalize_wire_model_id(raw);
    if lowered.starts_with('~') {
        return lowered;
    }
    let without_effort = strip_colon_effort_suffix(&lowered);
    let without_ctx = strip_context_window_suffix(without_effort);
    let leaf = strip_provider_prefix(without_ctx);
    let normalized = normalize_claude_slug_version(leaf);
    strip_claude_date_suffix(&normalized).to_owned()
}
