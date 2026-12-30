// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::path::Path;

use crate::{
    ParsedGuidanceDoc, ParsedReviewLensContext, ParsedReviewLensDoc, ParsedSkillDoc,
    RawModelGuidanceFrontmatter, RawReviewLensFrontmatter, RawSkillFrontmatter, SkillAction,
    SkillDelivery, SkillRole, SkillTier, SkillsBuildError,
};

pub(crate) fn collect_language_extensions(skills: &[ParsedSkillDoc]) -> BTreeSet<String> {
    skills
        .iter()
        .filter(|skill| skill.tier == SkillTier::Language)
        .flat_map(|skill| skill.extensions.iter().cloned())
        .collect()
}

fn validate_id_charset(path: &Path, id: &str) -> Result<(), SkillsBuildError> {
    let trimmed = id.trim();
    if trimmed.is_empty() || trimmed != id {
        return Err(SkillsBuildError::Validation {
            path: path.to_path_buf(),
            message: String::from("id must be non-empty without surrounding whitespace"),
        });
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(SkillsBuildError::Validation {
            path: path.to_path_buf(),
            message: format!("id '{id}' must use lowercase ASCII letters, digits, or '-'"),
        });
    }
    Ok(())
}

fn validate_id_matches_stem(path: &Path, id: &str) -> Result<(), SkillsBuildError> {
    validate_id_charset(path, id)?;
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| SkillsBuildError::NonUtf8Path(path.to_path_buf()))?;
    if stem != id {
        return Err(SkillsBuildError::Validation {
            path: path.to_path_buf(),
            message: format!("id '{id}' must match file stem '{stem}'"),
        });
    }
    Ok(())
}

fn validate_non_empty(path: &Path, field: &str, value: &str) -> Result<(), SkillsBuildError> {
    if value.trim().is_empty() {
        return Err(SkillsBuildError::Validation {
            path: path.to_path_buf(),
            message: format!("{field} must not be empty"),
        });
    }
    Ok(())
}

fn parse_unique_enum_list<T: Copy + PartialEq>(
    path: &Path,
    field: &str,
    raw: &[String],
    parse: fn(&str) -> Option<T>,
) -> Result<Vec<T>, SkillsBuildError> {
    let mut parsed = Vec::with_capacity(raw.len());
    for item in raw {
        let value = parse(item).ok_or_else(|| SkillsBuildError::Validation {
            path: path.to_path_buf(),
            message: format!("unknown entry '{item}' in {field}"),
        })?;
        if parsed.contains(&value) {
            return Err(SkillsBuildError::Validation {
                path: path.to_path_buf(),
                message: format!("duplicate entry '{item}' in {field}"),
            });
        }
        parsed.push(value);
    }
    Ok(parsed)
}

fn validate_extensions(path: &Path, extensions: &[String]) -> Result<(), SkillsBuildError> {
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for ext in extensions {
        if !ext.starts_with('.')
            || ext.len() < 2
            || !ext[1..]
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        {
            return Err(SkillsBuildError::Validation {
                path: path.to_path_buf(),
                message: format!("extension '{ext}' must be lowercase ASCII starting with '.'"),
            });
        }
        if !seen.insert(ext.as_str()) {
            return Err(SkillsBuildError::Validation {
                path: path.to_path_buf(),
                message: format!("duplicate extension '{ext}'"),
            });
        }
    }
    Ok(())
}

fn validate_unique_strings(
    path: &Path,
    field: &str,
    values: &[String],
) -> Result<(), SkillsBuildError> {
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for value in values {
        if !seen.insert(value.as_str()) {
            return Err(SkillsBuildError::Validation {
                path: path.to_path_buf(),
                message: format!("duplicate entry '{value}' in {field}"),
            });
        }
    }
    Ok(())
}

fn validate_patterns(
    path: &Path,
    field: &str,
    patterns: &[String],
) -> Result<(), SkillsBuildError> {
    for pattern in patterns {
        let trimmed = pattern.trim();
        if trimmed.is_empty() || trimmed != pattern {
            return Err(SkillsBuildError::Validation {
                path: path.to_path_buf(),
                message: format!("{field} entry '{pattern}' must be non-empty and trimmed"),
            });
        }
    }
    Ok(())
}

pub(crate) fn validate_skill(
    path: &Path,
    raw: RawSkillFrontmatter,
    body: &str,
) -> Result<ParsedSkillDoc, SkillsBuildError> {
    validate_id_matches_stem(path, &raw.id)?;
    validate_non_empty(path, "title", &raw.title)?;
    validate_non_empty(path, "description", &raw.description)?;

    let delivery =
        SkillDelivery::parse(&raw.delivery).ok_or_else(|| SkillsBuildError::Validation {
            path: path.to_path_buf(),
            message: format!("unknown delivery '{}'", raw.delivery),
        })?;
    let tier = SkillTier::parse(&raw.tier).ok_or_else(|| SkillsBuildError::Validation {
        path: path.to_path_buf(),
        message: format!("unknown tier '{}'", raw.tier),
    })?;
    let roles = parse_unique_enum_list(path, "roles", &raw.roles, SkillRole::parse)?;
    let default_for_roles = parse_unique_enum_list(
        path,
        "default_for_roles",
        &raw.default_for_roles,
        SkillRole::parse,
    )?;
    let actions = parse_unique_enum_list(path, "actions", &raw.actions, SkillAction::parse)?;

    if roles.is_empty() {
        return Err(SkillsBuildError::Validation {
            path: path.to_path_buf(),
            message: String::from("roles must not be empty"),
        });
    }
    for role in &default_for_roles {
        if !roles.contains(role) {
            return Err(SkillsBuildError::Validation {
                path: path.to_path_buf(),
                message: format!(
                    "default_for_roles entry '{}' must also appear in roles",
                    role.as_str()
                ),
            });
        }
    }
    validate_extensions(path, &raw.extensions)?;
    validate_patterns(path, "repo_path_patterns", &raw.repo_path_patterns)?;
    validate_patterns(path, "touched_path_patterns", &raw.touched_path_patterns)?;
    validate_patterns(path, "signal_terms", &raw.signal_terms)?;
    validate_skill_delivery_and_tier(path, delivery, tier, &default_for_roles, &raw)?;

    Ok(ParsedSkillDoc {
        id: raw.id,
        title: raw.title,
        description: raw.description,
        delivery,
        tier,
        roles,
        default_for_roles,
        actions,
        extensions: raw.extensions,
        repo_path_patterns: raw.repo_path_patterns,
        touched_path_patterns: raw.touched_path_patterns,
        signal_terms: raw.signal_terms,
        body: body.to_owned(),
    })
}

fn validate_skill_delivery_and_tier(
    path: &Path,
    delivery: SkillDelivery,
    tier: SkillTier,
    default_for_roles: &[SkillRole],
    raw: &RawSkillFrontmatter,
) -> Result<(), SkillsBuildError> {
    let has_triggers = !raw.actions.is_empty()
        || !raw.repo_path_patterns.is_empty()
        || !raw.touched_path_patterns.is_empty()
        || !raw.signal_terms.is_empty();

    if delivery == SkillDelivery::OnDemand {
        if tier != SkillTier::Scoped
            || !default_for_roles.is_empty()
            || !raw.extensions.is_empty()
            || has_triggers
        {
            return Err(SkillsBuildError::Validation {
                path: path.to_path_buf(),
                message: String::from(
                    "on_demand skills must be tier=scoped without defaults, extensions, or auto triggers",
                ),
            });
        }
        return Ok(());
    }

    match tier {
        SkillTier::Universal | SkillTier::CodingCore => {
            if !default_for_roles.is_empty() || !raw.extensions.is_empty() || has_triggers {
                return Err(SkillsBuildError::Validation {
                    path: path.to_path_buf(),
                    message: format!(
                        "{} skills must not declare default_for_roles, triggers, or extensions",
                        tier.as_str()
                    ),
                });
            }
        }
        SkillTier::Scoped => {
            if !raw.extensions.is_empty() {
                return Err(SkillsBuildError::Validation {
                    path: path.to_path_buf(),
                    message: String::from("scoped skills must not declare extensions"),
                });
            }
            if !has_triggers && default_for_roles.is_empty() {
                return Err(SkillsBuildError::Validation {
                    path: path.to_path_buf(),
                    message: String::from(
                        "auto scoped skills must declare default_for_roles or at least one trigger",
                    ),
                });
            }
        }
        SkillTier::Language => {
            if raw.extensions.is_empty() {
                return Err(SkillsBuildError::Validation {
                    path: path.to_path_buf(),
                    message: String::from("language skills must declare at least one extension"),
                });
            }
            if !default_for_roles.is_empty() || has_triggers {
                return Err(SkillsBuildError::Validation {
                    path: path.to_path_buf(),
                    message: String::from(
                        "language skills must not declare default_for_roles or scoped triggers",
                    ),
                });
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_guidance(
    path: &Path,
    raw: RawModelGuidanceFrontmatter,
    body: &str,
) -> Result<ParsedGuidanceDoc, SkillsBuildError> {
    let id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| SkillsBuildError::NonUtf8Path(path.to_path_buf()))?
        .to_owned();
    validate_id_charset(path, &id)?;
    if raw.models.is_empty() {
        return Err(SkillsBuildError::Validation {
            path: path.to_path_buf(),
            message: String::from("models must not be empty"),
        });
    }
    let mut seen: Vec<&str> = Vec::with_capacity(raw.models.len());
    for slug in &raw.models {
        let trimmed = slug.trim();
        let valid_chars = !trimmed.is_empty()
            && trimmed == slug
            && trimmed.bytes().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'.' | b'_')
            });
        if !valid_chars {
            return Err(SkillsBuildError::Validation {
                path: path.to_path_buf(),
                message: format!(
                    "model slug '{slug}' must be a fixed lowercase canonical slug using [a-z0-9._-]"
                ),
            });
        }
        if trimmed.starts_with("claude-") && trimmed.contains('.') {
            return Err(SkillsBuildError::Validation {
                path: path.to_path_buf(),
                message: format!(
                    "model slug '{slug}' must use hyphenated Claude versions (e.g. claude-opus-5-5)"
                ),
            });
        }
        if seen.contains(&trimmed) {
            return Err(SkillsBuildError::Validation {
                path: path.to_path_buf(),
                message: format!("duplicate model slug '{slug}' in models"),
            });
        }
        seen.push(trimmed);
    }
    Ok(ParsedGuidanceDoc {
        id,
        models: raw.models,
        body: body.to_owned(),
    })
}

pub(crate) fn validate_unique_guidance_models(
    dir: &Path,
    docs: &[ParsedGuidanceDoc],
) -> Result<(), SkillsBuildError> {
    let mut owners: std::collections::BTreeMap<&str, &str> = std::collections::BTreeMap::new();
    for doc in docs {
        for slug in &doc.models {
            if let Some(prev) = owners.insert(slug.as_str(), doc.id.as_str()) {
                return Err(SkillsBuildError::Validation {
                    path: dir.join(format!("{}.md", doc.id)),
                    message: format!("model slug '{slug}' is already declared in '{prev}.md'"),
                });
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_review_lens(
    path: &Path,
    raw: RawReviewLensFrontmatter,
    body: &str,
    language_extensions: &BTreeSet<String>,
) -> Result<ParsedReviewLensDoc, SkillsBuildError> {
    validate_id_matches_stem(path, &raw.id)?;
    validate_non_empty(path, "title", &raw.title)?;
    validate_non_empty(path, "description", &raw.description)?;
    validate_extensions(path, &raw.extensions)?;
    validate_patterns(path, "path_patterns", &raw.path_patterns)?;
    validate_patterns(path, "signal_terms", &raw.signal_terms)?;
    validate_unique_strings(path, "path_patterns", &raw.path_patterns)?;
    validate_unique_strings(path, "signal_terms", &raw.signal_terms)?;
    let actions = parse_unique_enum_list(path, "actions", &raw.actions, SkillAction::parse)?;

    let always = raw.always.unwrap_or(false);
    let require_touched_surface = raw.require_touched_surface.unwrap_or(false);
    let inherit_language_extensions = raw.inherit_language_extensions.unwrap_or(false);
    if always && (require_touched_surface || inherit_language_extensions) {
        return Err(SkillsBuildError::Validation {
            path: path.to_path_buf(),
            message: String::from(
                "always-active review lenses must not set require_touched_surface or inherit_language_extensions",
            ),
        });
    }

    let extensions = if inherit_language_extensions {
        let mut merged = language_extensions.clone();
        merged.extend(raw.extensions);
        merged.into_iter().collect()
    } else {
        raw.extensions
    };

    let has_triggers =
        !extensions.is_empty() || !raw.path_patterns.is_empty() || !raw.signal_terms.is_empty();
    if always && has_triggers {
        return Err(SkillsBuildError::Validation {
            path: path.to_path_buf(),
            message: String::from(
                "always-active review lenses must not declare extensions, path_patterns, or signal_terms",
            ),
        });
    }
    if !always && !has_triggers {
        return Err(SkillsBuildError::Validation {
            path: path.to_path_buf(),
            message: String::from(
                "conditional review lenses must declare at least one of extensions, path_patterns, signal_terms, or inherit_language_extensions",
            ),
        });
    }
    if require_touched_surface && extensions.is_empty() && raw.path_patterns.is_empty() {
        return Err(SkillsBuildError::Validation {
            path: path.to_path_buf(),
            message: String::from(
                "review lenses with require_touched_surface must declare extensions or path_patterns",
            ),
        });
    }

    Ok(ParsedReviewLensDoc {
        id: raw.id,
        title: raw.title,
        description: raw.description,
        always,
        require_touched_surface,
        context: ParsedReviewLensContext {
            include_language_skills: raw.include_language_skills,
            include_board_context: raw.include_board_context,
            include_agents_md: raw.include_agents_md,
        },
        actions,
        extensions,
        path_patterns: raw.path_patterns,
        signal_terms: raw.signal_terms,
        body: body.to_owned(),
    })
}

pub(crate) fn validate_review_lens_set(
    dir: &Path,
    docs: &[ParsedReviewLensDoc],
) -> Result<(), SkillsBuildError> {
    if docs.is_empty() {
        return Err(SkillsBuildError::Validation {
            path: dir.to_path_buf(),
            message: String::from("review-lenses directory must contain at least one lens"),
        });
    }
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for doc in docs {
        if !seen.insert(doc.id.as_str()) {
            return Err(SkillsBuildError::Validation {
                path: dir.join(format!("{}.md", doc.id)),
                message: format!("duplicate review lens id '{}'", doc.id),
            });
        }
    }
    Ok(())
}
