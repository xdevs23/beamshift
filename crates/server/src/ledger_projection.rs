// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;

use beamshift_core::ledger::{
    Block, BlockPayload, InjectedContextItem, InjectedItemKind, SkillInjectionPhase, StatusKind,
};
use beamshift_skills::{ModelGuidanceEntry, SkillEntry};

#[cfg(test)]
#[path = "ledger_projection_tests.rs"]
mod tests;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedSystemPrefix(String);

impl SealedSystemPrefix {
    #[must_use]
    pub fn from_ledger(blocks: &[Block]) -> Option<Self> {
        let mut parts: Vec<&str> = Vec::new();
        for block in blocks {
            match &block.payload {
                BlockPayload::SystemPrompt { content } => {
                    if !content.is_empty() {
                        parts.push(content.as_str());
                    }
                }
                BlockPayload::ConversationConfig { .. } | BlockPayload::Title { .. } => {}
                _ => break,
            }
        }
        (!parts.is_empty()).then(|| Self(parts.join("\n\n")))
    }

    #[must_use]
    pub const fn legacy_static_base(content: String) -> Self {
        Self(content)
    }

    #[must_use]
    pub fn into_string(self) -> String {
        self.0
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[must_use]
pub fn announced_injection_keys(blocks: &[Block]) -> BTreeSet<(InjectedItemKind, String)> {
    let start_idx = blocks
        .iter()
        .rposition(|block| {
            matches!(
                block.payload,
                BlockPayload::Status {
                    kind: StatusKind::Compacted { .. }
                }
            )
        })
        .map_or(0, |idx| idx + 1);

    let mut announced = BTreeSet::new();
    for block in &blocks[start_idx..] {
        if let BlockPayload::SkillInjection { items, .. } = &block.payload {
            announced.extend(items.iter().map(|item| (item.kind, item.id.clone())));
        }
    }
    announced
}

#[must_use]
pub fn project_skill_injection_block(
    phase: SkillInjectionPhase,
    items: &[InjectedContextItem],
) -> String {
    if items.is_empty() {
        return String::new();
    }

    let mut out = String::from(match phase {
        SkillInjectionPhase::SessionStart => {
            "# Beamshift Engineering Guidance\n\nFollow these active built-in Beamshift rules for this session.\n"
        }
        SkillInjectionPhase::TurnAddendum => "# Additional Active Beamshift Guidance\n",
        SkillInjectionPhase::ModelGuidance => "# Model Guidance\n",
        SkillInjectionPhase::SubagentStart => "# Subagent Context & Guidance\n",
    });

    for item in items {
        append_injected_item_section(&mut out, item);
    }
    out
}

fn append_injected_item_section(out: &mut String, item: &InjectedContextItem) {
    out.push_str("\n## ");
    match item.kind {
        InjectedItemKind::ModelGuidance if item.title.is_empty() || item.title == item.id => {
            out.push_str(&item.id);
        }
        InjectedItemKind::Skill | InjectedItemKind::ModelGuidance => {
            append_titled_id(out, &item.title, &item.id);
        }
        InjectedItemKind::ReviewProtocol
            if item.title.is_empty() || item.title.eq_ignore_ascii_case("review protocol") =>
        {
            append_titled_id(out, "Review Protocol", &item.id);
        }
        InjectedItemKind::ReviewProtocol => {
            out.push_str("Review Protocol: ");
            append_titled_id(out, &item.title, &item.id);
        }
        InjectedItemKind::ReviewLens => {
            out.push_str("Review Lens: ");
            append_titled_id(out, &item.title, &item.id);
        }
    }
    out.push_str("\n\n");
    out.push_str(&item.content);
    if !item.content.ends_with('\n') {
        out.push('\n');
    }
}

fn append_titled_id(out: &mut String, title: &str, id: &str) {
    out.push_str(title);
    out.push_str(" (");
    out.push_str(id);
    out.push(')');
}

#[must_use]
pub fn build_skill_injection_items(skills: &[&SkillEntry]) -> Vec<InjectedContextItem> {
    skills
        .iter()
        .map(|skill| InjectedContextItem {
            id: skill.id.to_owned(),
            title: skill.title.to_owned(),
            kind: InjectedItemKind::Skill,
            content: skill.body.to_owned(),
        })
        .collect()
}

#[must_use]
pub fn build_model_guidance_items(entries: &[&ModelGuidanceEntry]) -> Vec<InjectedContextItem> {
    entries
        .iter()
        .map(|entry| InjectedContextItem {
            id: entry.id.to_owned(),
            title: entry.id.to_owned(),
            kind: InjectedItemKind::ModelGuidance,
            content: entry.body.to_owned(),
        })
        .collect()
}
