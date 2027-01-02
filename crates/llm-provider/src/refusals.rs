// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::sync::Mutex;

use beamshift_contracts::llm::ProviderInstanceId;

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
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RefusalKey {
    instance_id: ProviderInstanceId,
    model: String,
}

#[derive(Debug, Default)]
pub struct LearnedRefusals {
    entries: Mutex<HashMap<RefusalKey, BTreeSet<LearnedRefusalFlag>>>,
}

impl LearnedRefusals {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn with_entries<R>(
        &self,
        f: impl FnOnce(&mut HashMap<RefusalKey, BTreeSet<LearnedRefusalFlag>>) -> R,
    ) -> R {
        let mut guard = match self.entries.lock() {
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
        self.with_entries(|map| {
            map.get(&key)
                .cloned()
                .map_or_else(AppliedRefusals::default, AppliedRefusals::from_flags)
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
        self.with_entries(|map| map.entry(key).or_default().insert(flag))
    }

    pub fn clear_model(&self, instance_id: &ProviderInstanceId, model: &str) {
        let key = RefusalKey {
            instance_id: instance_id.clone(),
            model: model.to_owned(),
        };
        self.with_entries(|map| {
            drop(map.remove(&key));
        });
    }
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

    if code_upper.as_deref() == Some("TOOL_OUTPUT")
        || msg_lower.contains("tool_output")
        || ((msg_lower.contains("tool") || msg_lower.contains("function_call_output"))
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
