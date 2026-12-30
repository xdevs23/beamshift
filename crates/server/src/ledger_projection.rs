// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;

use beamshift_core::ledger::{
    Block, BlockPayload, InjectedContextItem, InjectedItemKind, Role, SkillInjectionPhase,
    StatusKind,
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
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[must_use]
pub fn blocks_since_last_compaction(blocks: &[Block]) -> &[Block] {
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
    &blocks[start_idx..]
}

fn is_model_progress_payload(payload: &BlockPayload) -> bool {
    matches!(
        payload,
        BlockPayload::Text {
            role: Role::Assistant,
            ..
        } | BlockPayload::Attachment {
            role: Role::Assistant,
            ..
        } | BlockPayload::Thinking { .. }
            | BlockPayload::ToolCall { .. }
            | BlockPayload::ToolResult { .. }
            | BlockPayload::ToolError { .. }
            | BlockPayload::SubagentNotification { .. }
    ) || matches!(
        payload,
        BlockPayload::Status { kind } if !matches!(kind, StatusKind::Interrupted { .. })
    )
}

fn is_new_turn_trigger_payload(payload: &BlockPayload) -> bool {
    matches!(
        payload,
        BlockPayload::Text {
            role: Role::User,
            ..
        } | BlockPayload::Attachment {
            role: Role::User,
            ..
        } | BlockPayload::ScheduledWake { .. }
            | BlockPayload::BoardNotification { .. }
            | BlockPayload::SubagentNotification { .. }
            | BlockPayload::SlashCommand { .. }
    )
}

fn effective_announced_items(blocks: &[Block]) -> Vec<&InjectedContextItem> {
    let mut committed: Vec<&InjectedContextItem> = Vec::new();
    let mut pending: Vec<&InjectedContextItem> = Vec::new();
    let mut failed_attempt_open = false;

    for block in blocks_since_last_compaction(blocks) {
        if failed_attempt_open {
            match &block.payload {
                BlockPayload::TurnRetry { .. } => {
                    failed_attempt_open = false;
                }
                payload if is_new_turn_trigger_payload(payload) => {
                    pending.clear();
                    failed_attempt_open = false;
                }
                BlockPayload::SkillInjection { items, .. } => {
                    pending.clear();
                    failed_attempt_open = false;
                    pending.extend(items.iter());
                }
                payload if is_model_progress_payload(payload) => {
                    committed.append(&mut pending);
                    failed_attempt_open = false;
                }
                _ => {}
            }
            continue;
        }

        match &block.payload {
            BlockPayload::SkillInjection { items, .. } => {
                pending.extend(items.iter());
            }
            BlockPayload::TurnError { .. }
            | BlockPayload::Status {
                kind: StatusKind::Interrupted { .. },
            } => {
                if !pending.is_empty() {
                    failed_attempt_open = true;
                }
            }
            payload if is_model_progress_payload(payload) => {
                committed.append(&mut pending);
            }
            _ => {}
        }
    }

    if !failed_attempt_open {
        committed.append(&mut pending);
    }
    committed
}

#[must_use]
pub fn announced_injection_keys(blocks: &[Block]) -> BTreeSet<(InjectedItemKind, String)> {
    effective_announced_items(blocks)
        .into_iter()
        .map(|item| (item.kind, item.id.clone()))
        .collect()
}

#[must_use]
pub fn latest_announced_item_content<'a>(
    blocks: &'a [Block],
    kind: InjectedItemKind,
    id: &str,
) -> Option<&'a str> {
    effective_announced_items(blocks)
        .into_iter()
        .rev()
        .find(|item| item.kind == kind && item.id == id)
        .map(|item| item.content.as_str())
}

#[must_use]
pub fn filter_unannounced_skills<'a>(
    skills: impl IntoIterator<Item = &'a SkillEntry>,
    announced: &BTreeSet<(InjectedItemKind, String)>,
) -> Vec<&'a SkillEntry> {
    skills
        .into_iter()
        .filter(|skill| !announced.contains(&(InjectedItemKind::Skill, skill.id.to_owned())))
        .collect()
}

#[must_use]
pub fn filter_unannounced_model_guidance<'a>(
    entries: impl IntoIterator<Item = &'a ModelGuidanceEntry>,
    announced: &BTreeSet<(InjectedItemKind, String)>,
) -> Vec<&'a ModelGuidanceEntry> {
    entries
        .into_iter()
        .filter(|entry| {
            !announced.contains(&(InjectedItemKind::ModelGuidance, entry.id.to_owned()))
        })
        .collect()
}

#[must_use]
pub fn project_skill_injection_block(
    phase: SkillInjectionPhase,
    items: &[InjectedContextItem],
) -> Option<String> {
    if items.is_empty() {
        return None;
    }

    let mut out = String::from(match phase {
        SkillInjectionPhase::SessionStart => "# Beamshift Engineering Guidance\n",
        SkillInjectionPhase::TurnAddendum => "# Additional Active Beamshift Guidance\n",
        SkillInjectionPhase::ModelGuidance => "# Model Guidance\n",
        SkillInjectionPhase::SubagentStart => "# Subagent Context & Guidance\n",
    });

    for item in items {
        append_injected_item_section(&mut out, item);
    }
    let trimmed = out.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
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
