// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;

use crate::matchers::{
    normalize_path, normalized_path_matches_pattern, tokenize_words, tokens_contain_phrase,
};
use crate::types::{
    ModelGuidanceEntry, ResolvedSkills, SkillDelivery, SkillEntry, SkillResolutionRequest,
    SkillRole, SkillTier,
};
use crate::{BUILTIN_MODEL_GUIDANCE, BUILTIN_SKILLS};

#[must_use]
pub fn on_demand_skills_for_role(role: SkillRole) -> Vec<&'static SkillEntry> {
    BUILTIN_SKILLS
        .iter()
        .filter(|skill| skill.delivery == SkillDelivery::OnDemand && skill.roles.contains(&role))
        .collect()
}

#[must_use]
pub fn find_on_demand_skill_for_role(id: &str, role: SkillRole) -> Option<&'static SkillEntry> {
    BUILTIN_SKILLS.iter().find(|skill| {
        skill.id == id && skill.delivery == SkillDelivery::OnDemand && skill.roles.contains(&role)
    })
}

#[must_use]
pub fn role_uses_language_skills(role: SkillRole) -> bool {
    BUILTIN_SKILLS.iter().any(|skill| {
        skill.delivery == SkillDelivery::Auto
            && skill.tier == SkillTier::Language
            && skill.roles.contains(&role)
    })
}

#[must_use]
pub fn role_uses_context_triggers(role: SkillRole) -> bool {
    BUILTIN_SKILLS.iter().any(|skill| {
        skill.delivery == SkillDelivery::Auto
            && skill.tier == SkillTier::Scoped
            && skill.roles.contains(&role)
            && (!skill.repo_path_patterns.is_empty()
                || !skill.touched_path_patterns.is_empty()
                || !skill.signal_terms.is_empty())
    })
}

#[must_use]
pub fn resolve_skills(request: &SkillResolutionRequest) -> ResolvedSkills<'static> {
    resolve_skills_from(BUILTIN_SKILLS, request)
}

#[must_use]
pub(crate) fn resolve_skills_from<'a>(
    entries: &'a [SkillEntry],
    request: &SkillResolutionRequest,
) -> ResolvedSkills<'a> {
    let role = request.role;
    let context_tokens = tokenize_words(&request.context_text);
    let normalized_repo_paths: Vec<String> = request
        .repo_paths
        .iter()
        .map(|path| normalize_path(path))
        .collect();
    let normalized_touched_paths: Vec<String> = request
        .touched_paths
        .iter()
        .map(|path| normalize_path(path))
        .collect();

    let mut active = Vec::new();
    let mut available_on_demand = Vec::new();

    for skill in entries {
        if skill.delivery == SkillDelivery::OnDemand {
            if skill.roles.contains(&role) {
                available_on_demand.push(skill);
            }
            continue;
        }
        let explicitly_requested = skill.tier == SkillTier::Scoped
            && skill
                .actions
                .iter()
                .any(|action| request.actions.contains(action));
        if !skill.roles.contains(&role) && !explicitly_requested {
            continue;
        }
        let is_active = match skill.tier {
            SkillTier::Universal | SkillTier::CodingCore => true,
            SkillTier::Language => skill
                .extensions
                .iter()
                .any(|ext| request.extensions.contains(*ext)),
            SkillTier::Scoped => {
                explicitly_requested
                    || skill.default_for_roles.contains(&role)
                    || matches_scoped_triggers(
                        skill,
                        &normalized_repo_paths,
                        &normalized_touched_paths,
                        &context_tokens,
                    )
            }
        };
        if is_active {
            active.push(skill);
        }
    }

    ResolvedSkills {
        active,
        available_on_demand,
    }
}

fn matches_scoped_triggers(
    skill: &SkillEntry,
    normalized_repo_paths: &[String],
    normalized_touched_paths: &[String],
    context_tokens: &[String],
) -> bool {
    if !skill.repo_path_patterns.is_empty()
        && normalized_repo_paths.iter().any(|path| {
            skill
                .repo_path_patterns
                .iter()
                .any(|pattern| normalized_path_matches_pattern(path, pattern))
        })
    {
        return true;
    }
    if !skill.touched_path_patterns.is_empty()
        && normalized_touched_paths.iter().any(|path| {
            skill
                .touched_path_patterns
                .iter()
                .any(|pattern| normalized_path_matches_pattern(path, pattern))
        })
    {
        return true;
    }
    if !skill.signal_terms.is_empty()
        && skill
            .signal_terms
            .iter()
            .any(|term| tokens_contain_phrase(context_tokens, term))
    {
        return true;
    }
    false
}

#[must_use]
pub fn resolve_model_guidance(canonical_model_slug: &str) -> Vec<&'static ModelGuidanceEntry> {
    resolve_model_guidance_from(BUILTIN_MODEL_GUIDANCE, canonical_model_slug)
}

#[must_use]
pub(crate) fn resolve_model_guidance_from<'a>(
    entries: &'a [ModelGuidanceEntry],
    canonical_model_slug: &str,
) -> Vec<&'a ModelGuidanceEntry> {
    if canonical_model_slug.is_empty() {
        return Vec::new();
    }
    entries
        .iter()
        .filter(|entry| entry.models.contains(&canonical_model_slug))
        .collect()
}

#[must_use]
pub fn resolve_guidance_for_models<'a, I>(
    canonical_model_slugs: I,
) -> Vec<&'static ModelGuidanceEntry>
where
    I: IntoIterator<Item = &'a str>,
{
    resolve_guidance_for_models_from(BUILTIN_MODEL_GUIDANCE, canonical_model_slugs)
}

#[must_use]
pub(crate) fn resolve_guidance_for_models_from<'a, 'b, I>(
    entries: &'a [ModelGuidanceEntry],
    canonical_model_slugs: I,
) -> Vec<&'a ModelGuidanceEntry>
where
    I: IntoIterator<Item = &'b str>,
{
    let mut matched_ids: BTreeSet<&'a str> = BTreeSet::new();
    for slug in canonical_model_slugs {
        matched_ids.extend(
            resolve_model_guidance_from(entries, slug)
                .into_iter()
                .map(|entry| entry.id),
        );
    }
    entries
        .iter()
        .filter(|entry| matched_ids.contains(entry.id))
        .collect()
}

#[must_use]
pub fn render_skills_prompt(resolved: &ResolvedSkills<'_>) -> String {
    let mut out = String::new();
    if !resolved.active.is_empty() {
        out.push_str("# Beamshift Engineering Guidance\n\n");
        out.push_str("Follow these active built-in Beamshift rules for this session.\n");
        for skill in &resolved.active {
            append_markdown_section(&mut out, skill.title, skill.id, skill.body);
        }
    }
    if !resolved.available_on_demand.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str("## Optional On-Demand Skills\n\n");
        out.push_str("Call `skill_load` with `skill_id` when requested:\n");
        for skill in &resolved.available_on_demand {
            out.push_str("- `");
            out.push_str(skill.id);
            out.push_str("`: ");
            out.push_str(skill.description);
            out.push('\n');
        }
    }
    out
}

#[must_use]
pub fn render_turn_skills_addendum(newly_matched: &[&SkillEntry]) -> String {
    if newly_matched.is_empty() {
        return String::new();
    }
    let mut out = String::from("# Additional Active Beamshift Guidance\n");
    for skill in newly_matched {
        append_markdown_section(&mut out, skill.title, skill.id, skill.body);
    }
    out
}

#[must_use]
pub fn render_model_guidance_prompt(entries: &[&ModelGuidanceEntry]) -> String {
    if entries.is_empty() {
        return String::new();
    }
    let mut out = String::from("# Model Guidance\n");
    for entry in entries {
        out.push_str("\n## ");
        out.push_str(entry.id);
        out.push_str("\n\n");
        out.push_str(entry.body);
        out.push('\n');
    }
    out
}

fn append_markdown_section(out: &mut String, title: &str, id: &str, body: &str) {
    out.push_str("\n## ");
    out.push_str(title);
    out.push_str(" (");
    out.push_str(id);
    out.push_str(")\n\n");
    out.push_str(body);
    out.push('\n');
}
