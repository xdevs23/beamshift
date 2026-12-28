// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;
use std::str::FromStr;

#[path = "../schema.rs"]
mod schema;

pub use schema::{SkillAction, SkillDelivery, SkillRole, SkillTier};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillActionParseError {
    pub value: String,
}

impl fmt::Display for SkillActionParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown skill action '{}'", self.value)
    }
}

impl Error for SkillActionParseError {}

impl FromStr for SkillAction {
    type Err = SkillActionParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw).ok_or_else(|| SkillActionParseError {
            value: raw.to_owned(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillRoleParseError {
    pub value: String,
}

impl fmt::Display for SkillRoleParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown skill role '{}'", self.value)
    }
}

impl Error for SkillRoleParseError {}

impl FromStr for SkillRole {
    type Err = SkillRoleParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw).ok_or_else(|| SkillRoleParseError {
            value: raw.to_owned(),
        })
    }
}

impl SkillRole {
    pub const SUBAGENT_ROLES: &[Self] = &[
        Self::Implementer,
        Self::Designer,
        Self::Copywriter,
        Self::Reviewer,
        Self::Scratch,
    ];

    #[must_use]
    pub fn from_subagent_role(raw_role: &str) -> Self {
        let normalized = raw_role.trim().to_ascii_lowercase();
        let segments: Vec<&str> = normalized
            .split(['-', '_', ' ', '/'])
            .filter(|segment| !segment.is_empty())
            .collect();

        if let Some(&first) = segments.first()
            && matches!(first, "reviewer" | "auditor")
        {
            return Self::Reviewer;
        }

        let effective_end = trim_trailing_revision_segments(&segments);
        if let Some(&head) = segments[..effective_end].last()
            && let Some(role) = match_role_token(head)
        {
            return role;
        }
        if let Some(&first) = segments.first()
            && let Some(role) = match_role_token(first)
        {
            return role;
        }
        Self::Scratch
    }
}

fn trim_trailing_revision_segments(segments: &[&str]) -> usize {
    let mut end = segments.len();
    while end > 1 && is_revision_suffix(segments[end - 1]) {
        end -= 1;
    }
    end
}

fn is_revision_suffix(token: &str) -> bool {
    if token.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    if let Some(rest) = token.strip_prefix(['r', 'v']) {
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

fn match_role_token(token: &str) -> Option<SkillRole> {
    match token {
        "implementer" | "coder" | "developer" | "fixer" => Some(SkillRole::Implementer),
        "reviewer" | "auditor" => Some(SkillRole::Reviewer),
        "designer" => Some(SkillRole::Designer),
        "copywriter" => Some(SkillRole::Copywriter),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SkillEntry {
    pub id: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub delivery: SkillDelivery,
    pub tier: SkillTier,
    pub roles: &'static [SkillRole],
    pub default_for_roles: &'static [SkillRole],
    pub actions: &'static [SkillAction],
    pub extensions: &'static [&'static str],
    pub repo_path_patterns: &'static [&'static str],
    pub touched_path_patterns: &'static [&'static str],
    pub signal_terms: &'static [&'static str],
    pub body: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelGuidanceEntry {
    pub id: &'static str,
    pub models: &'static [&'static str],
    pub body: &'static str,
}

#[derive(Debug, Clone)]
pub struct SkillResolutionRequest {
    pub role: SkillRole,
    pub extensions: BTreeSet<String>,
    pub repo_paths: Vec<String>,
    pub touched_paths: Vec<String>,
    pub context_text: String,
    pub actions: BTreeSet<SkillAction>,
}

impl SkillResolutionRequest {
    #[must_use]
    pub fn for_role(role: SkillRole) -> Self {
        Self {
            role,
            extensions: BTreeSet::new(),
            repo_paths: Vec::new(),
            touched_paths: Vec::new(),
            context_text: String::new(),
            actions: BTreeSet::new(),
        }
    }

    #[must_use]
    pub fn with_extensions(mut self, extensions: BTreeSet<String>) -> Self {
        self.extensions = extensions;
        self
    }

    #[must_use]
    pub fn with_repo_paths(mut self, repo_paths: Vec<String>) -> Self {
        self.repo_paths = repo_paths;
        self
    }

    #[must_use]
    pub fn with_touched_paths(mut self, touched_paths: Vec<String>) -> Self {
        self.touched_paths = touched_paths;
        self
    }

    #[must_use]
    pub fn with_context_text(mut self, context_text: impl Into<String>) -> Self {
        self.context_text = context_text.into();
        self
    }

    #[must_use]
    pub fn with_actions(mut self, actions: BTreeSet<SkillAction>) -> Self {
        self.actions = actions;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSkills<'a> {
    pub active: Vec<&'a SkillEntry>,
    pub available_on_demand: Vec<&'a SkillEntry>,
}
