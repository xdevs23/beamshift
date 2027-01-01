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

impl SkillAction {
    #[must_use]
    pub fn inferred_from_subagent_role(raw_role: &str) -> BTreeSet<Self> {
        let normalized = raw_role.trim().to_ascii_lowercase();
        let segments = split_role_segments(&normalized);
        let effective_end = trim_trailing_revision_segments(&segments);
        let effective = &segments[..effective_end];
        let mut actions = BTreeSet::new();
        if effective.first() == Some(&"security") || effective.last() == Some(&"security") {
            actions.extend([Self::SecurityAndPrivacy]);
        }
        actions
    }
}

impl SkillRole {
    pub const SUBAGENT_ROLES: &[Self] = &[
        Self::Implementer,
        Self::LowLevelEngineering,
        Self::QuickMechanical,
        Self::Security,
        Self::Designer,
        Self::Copywriter,
        Self::Reviewer,
        Self::Scratch,
    ];

    #[must_use]
    pub fn from_subagent_role(raw_role: &str) -> Self {
        let normalized = raw_role.trim().to_ascii_lowercase();
        let segments = split_role_segments(&normalized);

        if let Some(&first) = segments.first()
            && matches!(first, "reviewer" | "auditor")
        {
            return Self::Reviewer;
        }

        let effective_end = trim_trailing_revision_segments(&segments);
        let effective = &segments[..effective_end];
        if matches!(effective, ["code", "review", ..]) {
            return Self::Reviewer;
        }
        if let Some(&head) = effective.last() {
            if let Some(role) = match_role_token(head) {
                return role;
            }
            if head == "review" {
                return Self::Reviewer;
            }
        }
        if let Some(&first) = effective.first()
            && let Some(role) = match_role_token(first)
        {
            return role;
        }
        if is_low_level_engineering(effective) {
            return Self::LowLevelEngineering;
        }
        if is_quick_mechanical(effective) {
            return Self::QuickMechanical;
        }
        Self::Scratch
    }
}

fn split_role_segments(normalized: &str) -> Vec<&str> {
    normalized
        .split(['-', '_', ' ', '/'])
        .filter(|segment| !segment.is_empty())
        .collect()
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
        "security" => Some(SkillRole::Security),
        "designer" => Some(SkillRole::Designer),
        "copywriter" => Some(SkillRole::Copywriter),
        _ => None,
    }
}

fn is_low_level_engineering(segments: &[&str]) -> bool {
    if segments.iter().any(|&token| {
        matches!(
            token,
            "research" | "researcher" | "audit" | "auditor" | "review" | "reviewer"
        )
    }) {
        return false;
    }
    matches!(
        segments,
        ["low", "level", ..]
            | [.., "low", "level"]
            | [.., "low", "level", "engineer" | "engineering"]
            | ["lowlevel", ..]
            | [.., "lowlevel"]
            | [.., "lowlevel", "engineer" | "engineering"]
    )
}

fn is_quick_mechanical(segments: &[&str]) -> bool {
    if segments.iter().any(|&token| {
        matches!(
            token,
            "research" | "researcher" | "audit" | "auditor" | "review" | "reviewer"
        )
    }) {
        return false;
    }
    if segments.contains(&"mechanical") {
        return true;
    }
    segments.contains(&"quick")
        && segments.iter().any(|&token| {
            matches!(
                token,
                "edit"
                    | "edits"
                    | "fix"
                    | "fixes"
                    | "chore"
                    | "chores"
                    | "rename"
                    | "renames"
                    | "format"
                    | "fmt"
                    | "title"
                    | "titles"
            )
        })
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewLensContext {
    pub include_language_skills: bool,
    pub include_board_context: bool,
    pub include_agents_md: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewLensEntry {
    pub id: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub always: bool,
    pub require_touched_surface: bool,
    pub context: ReviewLensContext,
    pub actions: &'static [SkillAction],
    pub extensions: &'static [&'static str],
    pub path_patterns: &'static [&'static str],
    pub signal_terms: &'static [&'static str],
    pub body: &'static str,
}

impl ReviewLensEntry {
    #[must_use]
    pub const fn include_language_skills(&self) -> bool {
        self.context.include_language_skills
    }

    #[must_use]
    pub const fn include_board_context(&self) -> bool {
        self.context.include_board_context
    }

    #[must_use]
    pub const fn include_agents_md(&self) -> bool {
        self.context.include_agents_md
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReviewLensSelectionRequest {
    pub touched_paths: Vec<String>,
    pub repo_paths: Vec<String>,
    pub extensions: BTreeSet<String>,
    pub context_text: String,
    pub requested_lenses: Option<BTreeSet<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedReviewLens {
    pub entry: &'static ReviewLensEntry,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedReviewLens {
    pub entry: &'static ReviewLensEntry,
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReviewLensSelection {
    pub selected: Vec<SelectedReviewLens>,
    pub skipped: Vec<SkippedReviewLens>,
    pub unknown_requested: Vec<String>,
}
