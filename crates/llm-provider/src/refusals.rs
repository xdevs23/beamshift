// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::sync::Mutex;

use beamshift_contracts::llm::{ProviderInstanceId, WireFormat};
use beamshift_core::ledger::Role;
use beamshift_ledger::projection::{ContentPart, FoldedHistory};

use crate::types::LlmRequest;

const MAX_LEARNED_REFUSALS_ENTRIES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LearnedRefusalFlag {
    LaterSystemAsUser,
    ToolMediaAsUser,
    OmitStreamOptions,
}

impl LearnedRefusalFlag {
    pub const ALL: &'static [Self] = &[
        Self::LaterSystemAsUser,
        Self::ToolMediaAsUser,
        Self::OmitStreamOptions,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LaterSystemAsUser => "later_system_as_user",
            Self::ToolMediaAsUser => "tool_media_as_user",
            Self::OmitStreamOptions => "omit_stream_options",
        }
    }
}

impl fmt::Display for LearnedRefusalFlag {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppliedRefusals {
    flags: BTreeSet<LearnedRefusalFlag>,
}

impl AppliedRefusals {
    #[must_use]
    pub fn from_flags(flags: BTreeSet<LearnedRefusalFlag>) -> Self {
        Self { flags }
    }

    #[must_use]
    pub fn contains(&self, flag: LearnedRefusalFlag) -> bool {
        self.flags.contains(&flag)
    }

    #[must_use]
    pub fn later_system_as_user(&self) -> bool {
        self.contains(LearnedRefusalFlag::LaterSystemAsUser)
    }

    #[must_use]
    pub fn tool_media_as_user(&self) -> bool {
        self.contains(LearnedRefusalFlag::ToolMediaAsUser)
    }

    #[must_use]
    pub fn omit_stream_options(&self) -> bool {
        self.contains(LearnedRefusalFlag::OmitStreamOptions)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.flags.is_empty()
    }

    #[must_use]
    pub fn with_flag(&self, flag: LearnedRefusalFlag) -> Self {
        let mut next = self.flags.clone();
        next.extend([flag]);
        Self { flags: next }
    }

    #[must_use]
    pub fn union(&self, other: &Self) -> Self {
        let mut next = self.flags.clone();
        next.extend(other.flags.iter().copied());
        Self { flags: next }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RefusalKey {
    instance_id: ProviderInstanceId,
    model: String,
}

#[derive(Debug, Clone, Default)]
struct RefusalEntry {
    flags: BTreeSet<LearnedRefusalFlag>,
    last_touched: u64,
}

#[derive(Debug, Default)]
struct RefusalsMapState {
    entries: HashMap<RefusalKey, RefusalEntry>,
    next_seq: u64,
}

impl RefusalsMapState {
    fn next_touch(&mut self) -> u64 {
        self.next_seq = self.next_seq.saturating_add(1);
        self.next_seq
    }

    fn ensure_capacity_for(&mut self, key: &RefusalKey) {
        if self.entries.contains_key(key) || self.entries.len() < MAX_LEARNED_REFUSALS_ENTRIES {
            return;
        }
        let victim = self
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.last_touched)
            .map(|(victim_key, _)| victim_key.clone());
        if let Some(victim_key) = victim {
            drop(self.entries.remove(&victim_key));
        }
    }
}

#[derive(Debug, Default)]
pub struct LearnedRefusals {
    state: Mutex<RefusalsMapState>,
}

impl LearnedRefusals {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn with_state<R>(&self, f: impl FnOnce(&mut RefusalsMapState) -> R) -> R {
        let mut guard = match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        f(&mut guard)
    }

    #[must_use]
    pub fn snapshot(&self, instance_id: &ProviderInstanceId, model: &str) -> AppliedRefusals {
        let key = RefusalKey {
            instance_id: instance_id.clone(),
            model: model.to_owned(),
        };
        self.with_state(|state| {
            let seq = state.next_touch();
            if let Some(entry) = state.entries.get_mut(&key) {
                entry.last_touched = seq;
                AppliedRefusals::from_flags(entry.flags.clone())
            } else {
                AppliedRefusals::default()
            }
        })
    }

    #[must_use]
    pub fn learn(
        &self,
        instance_id: &ProviderInstanceId,
        model: &str,
        flag: LearnedRefusalFlag,
    ) -> bool {
        let key = RefusalKey {
            instance_id: instance_id.clone(),
            model: model.to_owned(),
        };
        self.with_state(|state| {
            state.ensure_capacity_for(&key);
            let seq = state.next_touch();
            let entry = state.entries.entry(key).or_default();
            entry.last_touched = seq;
            entry.flags.insert(flag)
        })
    }

    pub fn clear_model(&self, instance_id: &ProviderInstanceId, model: &str) {
        let key = RefusalKey {
            instance_id: instance_id.clone(),
            model: model.to_owned(),
        };
        self.with_state(|state| {
            drop(state.entries.remove(&key));
        });
    }

    pub fn remove_instance(&self, instance_id: &ProviderInstanceId) {
        self.with_state(|state| {
            state
                .entries
                .retain(|key, _| key.instance_id != *instance_id);
        });
    }

    #[must_use]
    pub fn entry_count(&self) -> usize {
        self.with_state(|state| state.entries.len())
    }
}

#[must_use]
pub(crate) fn quirk_applies_to_request(
    flag: LearnedRefusalFlag,
    request: &LlmRequest,
    stream: bool,
) -> bool {
    match flag {
        LearnedRefusalFlag::LaterSystemAsUser => request
            .history
            .messages
            .iter()
            .any(|msg| msg.role == Role::System),
        LearnedRefusalFlag::ToolMediaAsUser => {
            request.wire_format == WireFormat::Responses
                && has_multipart_tool_output(&request.history)
        }
        LearnedRefusalFlag::OmitStreamOptions => {
            stream && request.wire_format == WireFormat::ChatCompletions
        }
    }
}

fn has_multipart_tool_output(history: &FoldedHistory) -> bool {
    for message in &history.messages {
        if message.role != Role::Tool {
            continue;
        }
        let mut tool_results = 0_usize;
        let mut has_media = false;
        for part in &message.parts {
            match part {
                ContentPart::ToolResult { .. } => {
                    tool_results = tool_results.saturating_add(1);
                }
                ContentPart::InlineMedia(_) | ContentPart::MediaReference(_) => {
                    has_media = true;
                }
                ContentPart::Text(_)
                | ContentPart::ToolUse { .. }
                | ContentPart::ReasoningPart(_) => {}
            }
        }
        if tool_results == 1 && has_media {
            return true;
        }
    }
    false
}

#[must_use]
pub fn classify_pre_output_quirk(
    status: Option<u16>,
    code: Option<&str>,
    message: &str,
) -> Option<LearnedRefusalFlag> {
    if let Some(code_val) = status
        && !matches!(code_val, 400 | 422)
    {
        return None;
    }
    let code_upper = code.map(str::to_ascii_uppercase);
    let msg_lower = message.to_ascii_lowercase();

    if code_upper.as_deref() == Some("SYSTEM_ORDER")
        || msg_lower.contains("system_order")
        || (msg_lower.contains("system")
            && (msg_lower.contains("must be first")
                || msg_lower.contains("only allowed at the beginning")
                || msg_lower.contains("only allowed at the start")
                || msg_lower.contains("only be the first")
                || msg_lower.contains("single system message")
                || msg_lower.contains("cannot appear after")))
    {
        return Some(LearnedRefusalFlag::LaterSystemAsUser);
    }

    let mentions_tool_output = msg_lower.contains("function_call_output")
        || msg_lower.contains("tool_output")
        || msg_lower.contains("tool output")
        || msg_lower.contains("tool_result")
        || msg_lower.contains("tool result")
        || msg_lower.contains("tool message")
        || (msg_lower.contains("tool") && msg_lower.contains("content"));

    if code_upper.as_deref() == Some("TOOL_OUTPUT")
        || msg_lower.contains("tool_output")
        || (mentions_tool_output
            && (msg_lower.contains("only supports text")
                || msg_lower.contains("must be a string")
                || msg_lower.contains("does not support image")
                || msg_lower.contains("does not support media")
                || msg_lower.contains("invalid content type")))
    {
        return Some(LearnedRefusalFlag::ToolMediaAsUser);
    }

    if code_upper.as_deref() == Some("NO_STREAM_OPTIONS")
        || (msg_lower.contains("stream_options")
            && (msg_lower.contains("unknown")
                || msg_lower.contains("unsupported")
                || msg_lower.contains("unrecognized")
                || msg_lower.contains("not allowed")
                || msg_lower.contains("extra_forbidden")
                || msg_lower.contains("unexpected")))
    {
        return Some(LearnedRefusalFlag::OmitStreamOptions);
    }

    None
}
