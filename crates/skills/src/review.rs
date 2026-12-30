// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;

use crate::detect::extract_extensions_from_paths;
use crate::matchers::{
    normalize_path, normalized_path_matches_pattern, tokenize_words, tokens_contain_phrase,
};
use crate::types::{
    ReviewLensEntry, ReviewLensSelection, ReviewLensSelectionRequest, SelectedReviewLens,
    SkillEntry, SkippedReviewLens,
};
use crate::{BUILTIN_REVIEW_LENSES, BUILTIN_REVIEW_PROTOCOL};

#[must_use]
pub fn all_review_lenses() -> &'static [ReviewLensEntry] {
    BUILTIN_REVIEW_LENSES
}

#[must_use]
pub fn review_protocol() -> &'static str {
    BUILTIN_REVIEW_PROTOCOL
}

#[must_use]
pub fn select_review_lenses(request: &ReviewLensSelectionRequest) -> ReviewLensSelection {
    select_review_lenses_from(BUILTIN_REVIEW_LENSES, request)
}

#[must_use]
pub(crate) fn select_review_lenses_from(
    lenses: &'static [ReviewLensEntry],
    request: &ReviewLensSelectionRequest,
) -> ReviewLensSelection {
    if let Some(requested) = &request.requested_lenses {
        return select_explicit_lenses(lenses, requested);
    }

    let ctx = SelectionContext::from_request(request);
    let mut selected = Vec::new();
    let mut skipped = Vec::new();
    for lens in lenses {
        match evaluate_lens(lens, &ctx) {
            Ok(chosen) => selected.push(chosen),
            Err(omitted) => skipped.push(omitted),
        }
    }

    ReviewLensSelection {
        selected,
        skipped,
        unknown_requested: Vec::new(),
    }
}

#[must_use]
pub fn render_review_lens_prompt(
    lens: &ReviewLensEntry,
    language_skills: &[&SkillEntry],
) -> String {
    render_review_lens_prompt_with_protocol(BUILTIN_REVIEW_PROTOCOL, lens, language_skills)
}

#[must_use]
pub(crate) fn render_review_lens_prompt_with_protocol(
    protocol: &str,
    lens: &ReviewLensEntry,
    language_skills: &[&SkillEntry],
) -> String {
    let mut out = String::new();
    out.push_str("# Review Protocol\n\n");
    out.push_str(protocol);
    out.push_str("\n\n# Review Lens: ");
    out.push_str(lens.title);
    out.push_str(" (");
    out.push_str(lens.id);
    out.push_str(")\n\n");
    out.push_str(lens.body);
    out.push('\n');

    if lens.include_language_skills() && !language_skills.is_empty() {
        out.push_str("\n# Active Language Rules\n");
        for skill in language_skills {
            out.push_str("\n## ");
            out.push_str(skill.title);
            out.push_str(" (");
            out.push_str(skill.id);
            out.push_str(")\n\n");
            out.push_str(skill.body);
            out.push('\n');
        }
    }

    out
}

fn select_explicit_lenses(
    lenses: &'static [ReviewLensEntry],
    requested: &BTreeSet<String>,
) -> ReviewLensSelection {
    let known_ids: BTreeSet<&str> = lenses.iter().map(|lens| lens.id).collect();
    let unknown_requested: Vec<String> = requested
        .iter()
        .filter(|id| !known_ids.contains(id.as_str()))
        .cloned()
        .collect();

    let mut selected = Vec::new();
    let mut skipped = Vec::new();
    for lens in lenses {
        if requested.contains(lens.id) {
            selected.push(SelectedReviewLens {
                entry: lens,
                reason: String::from("explicitly requested"),
            });
        } else {
            skipped.push(SkippedReviewLens {
                entry: lens,
                reason: String::from("not in requested lenses"),
            });
        }
    }

    ReviewLensSelection {
        selected,
        skipped,
        unknown_requested,
    }
}

struct SelectionContext {
    active_paths: Vec<String>,
    active_extensions: BTreeSet<String>,
    context_tokens: Vec<String>,
    uses_touched_scope: bool,
}

impl SelectionContext {
    fn from_request(request: &ReviewLensSelectionRequest) -> Self {
        let normalized_touched_paths: Vec<String> = request
            .touched_paths
            .iter()
            .map(|path| normalize_path(path))
            .filter(|path| !path.is_empty())
            .collect();
        let uses_touched_scope = !normalized_touched_paths.is_empty();
        let request_extensions: BTreeSet<String> = request
            .extensions
            .iter()
            .filter_map(|ext| normalize_extension(ext))
            .collect();

        let (active_paths, active_extensions) = if uses_touched_scope {
            let mut exts = extract_extensions_from_paths(&request.touched_paths);
            if !request_extensions.is_empty() {
                let repo_extensions = extract_extensions_from_paths(&request.repo_paths);
                for ext in request_extensions {
                    let untouched_repo_only =
                        repo_extensions.contains(&ext) && !exts.contains(&ext);
                    if !untouched_repo_only {
                        exts.extend([ext]);
                    }
                }
            }
            (normalized_touched_paths, exts)
        } else {
            let normalized_repo_paths: Vec<String> = request
                .repo_paths
                .iter()
                .map(|path| normalize_path(path))
                .filter(|path| !path.is_empty())
                .collect();
            let mut exts = extract_extensions_from_paths(&request.repo_paths);
            exts.extend(request_extensions);
            (normalized_repo_paths, exts)
        };
        let context_tokens = tokenize_words(&request.context_text);

        Self {
            active_paths,
            active_extensions,
            context_tokens,
            uses_touched_scope,
        }
    }

    fn active_paths(&self) -> &[String] {
        &self.active_paths
    }

    fn scope_label(&self) -> &'static str {
        if self.uses_touched_scope {
            "touched files"
        } else {
            "repository files"
        }
    }
}

fn evaluate_lens(
    lens: &'static ReviewLensEntry,
    ctx: &SelectionContext,
) -> Result<SelectedReviewLens, SkippedReviewLens> {
    if lens.always {
        return Ok(SelectedReviewLens {
            entry: lens,
            reason: String::from("always active"),
        });
    }

    let scope_label = ctx.scope_label();
    if let Some(ext) = lens_matches_extensions(lens, &ctx.active_extensions) {
        return Ok(SelectedReviewLens {
            entry: lens,
            reason: format!("matched {scope_label} extension {ext}"),
        });
    }

    if let Some(pattern) = lens_matches_path_pattern(lens, ctx.active_paths()) {
        return Ok(SelectedReviewLens {
            entry: lens,
            reason: format!("matched {scope_label} path pattern '{pattern}'"),
        });
    }

    if let Some(term) = lens_matches_signal_term(lens, &ctx.context_tokens) {
        if !lens.require_touched_surface {
            return Ok(SelectedReviewLens {
                entry: lens,
                reason: format!("matched context signal '{term}'"),
            });
        }
        return Err(SkippedReviewLens {
            entry: lens,
            reason: format!("no matching {scope_label} surface"),
        });
    }

    let reason = if ctx.active_paths().is_empty() && ctx.active_extensions.is_empty() {
        String::from("no files or matching context signals")
    } else {
        format!("no matching {scope_label} or context signals")
    };
    Err(SkippedReviewLens {
        entry: lens,
        reason,
    })
}

fn lens_matches_extensions(
    lens: &ReviewLensEntry,
    extensions: &BTreeSet<String>,
) -> Option<&'static str> {
    lens.extensions
        .iter()
        .copied()
        .find(|ext| extensions.contains(*ext))
}

fn lens_matches_path_pattern(lens: &ReviewLensEntry, paths: &[String]) -> Option<&'static str> {
    lens.path_patterns.iter().copied().find(|pattern| {
        paths
            .iter()
            .any(|path| normalized_path_matches_pattern(path, pattern))
    })
}

fn lens_matches_signal_term(
    lens: &ReviewLensEntry,
    context_tokens: &[String],
) -> Option<&'static str> {
    lens.signal_terms
        .iter()
        .copied()
        .find(|term| tokens_contain_phrase(context_tokens, term))
}

fn normalize_extension(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let ext = trimmed.strip_prefix('.').unwrap_or(trimmed);
    if ext.is_empty() || !ext.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return None;
    }
    let mut normalized = String::with_capacity(ext.len() + 1);
    normalized.push('.');
    normalized.push_str(&ext.to_ascii_lowercase());
    Some(normalized)
}
