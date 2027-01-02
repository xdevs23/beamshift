// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    CUSTOM_MODEL_DEFAULT_EFFORT, CUSTOM_MODEL_FALLBACK_EFFORTS, CuratedModelEntryDto, HarnessId,
    ManagerModelDto, ModelRoleDefaultDto, ModelsSettingsHarnessDto, ReasoningEffortLevel,
    RoleModelEntryWire, role_generation_needs,
};

use super::super::logic::effort_label;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in super::super) struct FormattedRoleEntry {
    pub primary: String,
    pub effort: Option<&'static str>,
    pub hidden: bool,
}

impl FormattedRoleEntry {
    #[must_use]
    pub(in super::super) fn aria_summary(&self) -> String {
        let mut base = match self.effort {
            Some(effort) => format!("{} {effort}", self.primary),
            None => self.primary.clone(),
        };
        if self.hidden {
            base.push_str(", Hidden");
        }
        base
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in super::super) struct SlotEffortInfo {
    pub model_name: String,
    pub selected_effort: ReasoningEffortLevel,
    pub default_effort: ReasoningEffortLevel,
    pub supported_efforts: Vec<ReasoningEffortLevel>,
    pub harness_allowed: bool,
}

#[must_use]
pub(in super::super) fn is_harness_allowed(
    harnesses: &[ModelsSettingsHarnessDto],
    harness: &HarnessId,
) -> bool {
    harnesses
        .iter()
        .any(|entry| entry.id == *harness && entry.allowed)
}

#[must_use]
pub(in super::super) fn format_role_entry(
    entry: &RoleModelEntryWire,
    models: &[CuratedModelEntryDto],
    harnesses: &[ModelsSettingsHarnessDto],
) -> FormattedRoleEntry {
    match entry {
        RoleModelEntryWire::SameAsConversation => FormattedRoleEntry {
            primary: String::from("Same as conversation"),
            effort: None,
            hidden: false,
        },
        RoleModelEntryWire::Specific {
            harness,
            model_id,
            reasoning_effort,
        } => {
            let found = models
                .iter()
                .find(|item| item.harness == *harness && item.id == *model_id);
            let primary = found.map_or_else(|| model_id.clone(), |item| item.name.clone());
            let allowed = is_harness_allowed(harnesses, harness);
            let hidden = !allowed || found.is_none_or(|item| !item.enabled || item.undiscovered);
            FormattedRoleEntry {
                primary,
                effort: Some(effort_label(*reasoning_effort)),
                hidden,
            }
        }
        RoleModelEntryWire::Unknown => FormattedRoleEntry {
            primary: String::from("Unknown"),
            effort: None,
            hidden: false,
        },
    }
}

#[must_use]
pub(in super::super) fn supported_efforts_for_model(
    harness: &HarnessId,
    model_id: &str,
    models: &[CuratedModelEntryDto],
) -> Vec<ReasoningEffortLevel> {
    let from_catalog = models
        .iter()
        .find(|item| item.harness == *harness && item.id == *model_id)
        .map(|item| {
            item.supported_efforts
                .iter()
                .copied()
                .filter(|effort| *effort != ReasoningEffortLevel::Unknown)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if from_catalog.is_empty() {
        CUSTOM_MODEL_FALLBACK_EFFORTS.to_vec()
    } else {
        from_catalog
    }
}

#[must_use]
pub(in super::super) fn slot_effort_info(
    entry: &RoleModelEntryWire,
    models: &[CuratedModelEntryDto],
    harnesses: &[ModelsSettingsHarnessDto],
) -> Option<SlotEffortInfo> {
    let RoleModelEntryWire::Specific {
        harness,
        model_id,
        reasoning_effort,
    } = entry
    else {
        return None;
    };
    let supported_efforts = supported_efforts_for_model(harness, model_id, models);
    if supported_efforts.is_empty() {
        return None;
    }
    let found = models
        .iter()
        .find(|item| item.harness == *harness && item.id == *model_id);
    let model_name = found.map_or_else(|| model_id.clone(), |item| item.name.clone());
    let default_effort = found.map_or(CUSTOM_MODEL_DEFAULT_EFFORT, |item| {
        if item.default_effort == ReasoningEffortLevel::Unknown {
            CUSTOM_MODEL_DEFAULT_EFFORT
        } else {
            item.default_effort
        }
    });
    Some(SlotEffortInfo {
        model_name,
        selected_effort: *reasoning_effort,
        default_effort,
        supported_efforts,
        harness_allowed: is_harness_allowed(harnesses, harness),
    })
}

#[must_use]
pub(in super::super) fn default_effort_for_role_spec(
    prefers_lowest_effort: bool,
    model_default_effort: ReasoningEffortLevel,
    supported_efforts: &[ReasoningEffortLevel],
) -> ReasoningEffortLevel {
    let supported: Vec<ReasoningEffortLevel> = supported_efforts
        .iter()
        .copied()
        .filter(|effort| *effort != ReasoningEffortLevel::Unknown)
        .collect();
    let fallback_default = if model_default_effort == ReasoningEffortLevel::Unknown {
        ReasoningEffortLevel::Medium
    } else {
        model_default_effort
    };
    if prefers_lowest_effort {
        return supported
            .iter()
            .copied()
            .min_by_key(|effort| effort.rank())
            .unwrap_or(fallback_default);
    }
    if supported.contains(&fallback_default) {
        return fallback_default;
    }
    supported
        .iter()
        .copied()
        .max_by_key(|effort| effort.rank())
        .unwrap_or(fallback_default)
}

#[must_use]
pub(in super::super) fn is_same_used_elsewhere(
    entries: &[RoleModelEntryWire],
    exclude_slot: Option<usize>,
) -> bool {
    entries.iter().enumerate().any(|(idx, entry)| {
        exclude_slot != Some(idx) && matches!(entry, RoleModelEntryWire::SameAsConversation)
    })
}

#[must_use]
pub(in super::super) fn is_specific_used_elsewhere(
    entries: &[RoleModelEntryWire],
    exclude_slot: Option<usize>,
    harness: &HarnessId,
    model_id: &str,
) -> bool {
    entries.iter().enumerate().any(|(idx, entry)| {
        exclude_slot != Some(idx)
            && matches!(
                entry,
                RoleModelEntryWire::Specific {
                    harness: existing_harness,
                    model_id: existing_model,
                    ..
                } if existing_harness == harness && existing_model == model_id
            )
    })
}

#[must_use]
pub(in super::super) fn used_models_excluding_slot(
    entries: &[RoleModelEntryWire],
    exclude_slot: Option<usize>,
) -> Vec<(HarnessId, String)> {
    entries
        .iter()
        .enumerate()
        .filter_map(|(idx, entry)| {
            if exclude_slot == Some(idx) {
                return None;
            }
            match entry {
                RoleModelEntryWire::Specific {
                    harness, model_id, ..
                } => Some((harness.clone(), model_id.clone())),
                RoleModelEntryWire::SameAsConversation | RoleModelEntryWire::Unknown => None,
            }
        })
        .collect()
}

#[must_use]
pub(in super::super) fn has_remaining_fallback_options(
    role: &ModelRoleDefaultDto,
    models: &[CuratedModelEntryDto],
    harnesses: &[ModelsSettingsHarnessDto],
) -> bool {
    if role.allow_same_as_conversation && !is_same_used_elsewhere(&role.entries, None) {
        return true;
    }
    let needs = if !role.generation_needs.requests.is_empty()
        || !role.generation_needs.outputs.is_empty()
    {
        role.generation_needs.clone()
    } else {
        role_generation_needs(role.role)
    };
    models.iter().any(|model| {
        model.enabled
            && !model.undiscovered
            && model
                .capabilities
                .as_ref()
                .is_none_or(|caps| caps.satisfies(&needs))
            && is_harness_allowed(harnesses, &model.harness)
            && !is_specific_used_elsewhere(&role.entries, None, &model.harness, &model.id)
    })
}

#[must_use]
pub(in super::super) fn set_slot_same_as_conversation(
    role: &ModelRoleDefaultDto,
    slot: usize,
) -> Option<Vec<RoleModelEntryWire>> {
    if !role.allow_same_as_conversation || slot >= role.entries.len() {
        return None;
    }
    if is_same_used_elsewhere(&role.entries, Some(slot)) {
        return None;
    }
    if matches!(
        role.entries.get(slot),
        Some(RoleModelEntryWire::SameAsConversation)
    ) {
        return None;
    }
    let mut next = role.entries.clone();
    next[slot] = RoleModelEntryWire::SameAsConversation;
    Some(next)
}

#[must_use]
pub(in super::super) fn select_role_model_entry(
    role: &ModelRoleDefaultDto,
    slot: Option<usize>,
    model: &ManagerModelDto,
) -> Option<Vec<RoleModelEntryWire>> {
    if is_specific_used_elsewhere(&role.entries, slot, &model.harness, &model.id) {
        return None;
    }
    if let Some(idx) = slot {
        if idx >= role.entries.len() {
            return None;
        }
        let current_effort = match role.entries.get(idx) {
            Some(RoleModelEntryWire::Specific {
                reasoning_effort, ..
            }) => Some(*reasoning_effort),
            _ => None,
        };
        let next_effort = current_effort
            .filter(|effort| model.supported_efforts.contains(effort))
            .unwrap_or_else(|| {
                default_effort_for_role_spec(
                    role.prefers_lowest_effort,
                    model.default_effort,
                    &model.supported_efforts,
                )
            });
        let replacement = RoleModelEntryWire::Specific {
            harness: model.harness.clone(),
            model_id: model.id.clone(),
            reasoning_effort: next_effort,
        };
        if role.entries.get(idx) == Some(&replacement) {
            return None;
        }
        let mut next = role.entries.clone();
        next[idx] = replacement;
        Some(next)
    } else {
        let mut next = role.entries.clone();
        next.push(RoleModelEntryWire::Specific {
            harness: model.harness.clone(),
            model_id: model.id.clone(),
            reasoning_effort: default_effort_for_role_spec(
                role.prefers_lowest_effort,
                model.default_effort,
                &model.supported_efforts,
            ),
        });
        Some(next)
    }
}

#[must_use]
pub(in super::super) fn set_slot_effort(
    role: &ModelRoleDefaultDto,
    slot: usize,
    effort: ReasoningEffortLevel,
) -> Option<Vec<RoleModelEntryWire>> {
    let Some(RoleModelEntryWire::Specific {
        harness,
        model_id,
        reasoning_effort,
    }) = role.entries.get(slot)
    else {
        return None;
    };
    if *reasoning_effort == effort {
        return None;
    }
    let mut next = role.entries.clone();
    next[slot] = RoleModelEntryWire::Specific {
        harness: harness.clone(),
        model_id: model_id.clone(),
        reasoning_effort: effort,
    };
    Some(next)
}

#[must_use]
pub(in super::super) fn append_same_as_conversation(
    role: &ModelRoleDefaultDto,
) -> Option<Vec<RoleModelEntryWire>> {
    if !role.allow_same_as_conversation || is_same_used_elsewhere(&role.entries, None) {
        return None;
    }
    let mut next = role.entries.clone();
    next.push(RoleModelEntryWire::SameAsConversation);
    Some(next)
}

#[must_use]
pub(in super::super) fn reorder_role_entries(
    entries: &[RoleModelEntryWire],
    from_idx: usize,
    to_idx: usize,
) -> Option<Vec<RoleModelEntryWire>> {
    if from_idx == to_idx || from_idx >= entries.len() || to_idx >= entries.len() {
        return None;
    }
    let mut next = entries.to_vec();
    let moved = next.remove(from_idx);
    next.insert(to_idx, moved);
    Some(next)
}

#[must_use]
pub(in super::super) fn compute_drop_target_index(
    from_idx: usize,
    over_idx: usize,
    after: bool,
) -> usize {
    let mut target = if after { over_idx + 1 } else { over_idx };
    if from_idx < target {
        target = target.saturating_sub(1);
    }
    target
}

#[must_use]
pub(in super::super) fn remove_role_entry(
    entries: &[RoleModelEntryWire],
    slot: usize,
) -> Option<Vec<RoleModelEntryWire>> {
    if entries.len() <= 1 || slot >= entries.len() {
        return None;
    }
    let mut next = entries.to_vec();
    drop(next.remove(slot));
    Some(next)
}
