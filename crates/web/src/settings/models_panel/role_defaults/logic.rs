// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    CUSTOM_MODEL_FALLBACK_EFFORTS, CuratedModelEntryDto, HarnessId, ModelRoleDefaultDto,
    ModelsSettingsHarnessDto, ReasoningEffortLevel, RoleModelEntryWire,
};

use super::super::logic::effort_label;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FormattedRoleEntry {
    pub primary: String,
    pub effort: Option<&'static str>,
    pub hidden: bool,
}

impl FormattedRoleEntry {
    #[must_use]
    pub(super) fn aria_summary(&self) -> String {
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

#[must_use]
pub(super) fn is_harness_allowed(
    harnesses: &[ModelsSettingsHarnessDto],
    harness: &HarnessId,
) -> bool {
    harnesses
        .iter()
        .any(|entry| entry.id == *harness && entry.allowed)
}

#[must_use]
pub(super) fn format_role_entry(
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
pub(super) fn supported_efforts_for_model(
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
pub(super) fn default_effort_for_role(
    role: &ModelRoleDefaultDto,
    model: &CuratedModelEntryDto,
) -> ReasoningEffortLevel {
    let supported: Vec<ReasoningEffortLevel> = model
        .supported_efforts
        .iter()
        .copied()
        .filter(|effort| *effort != ReasoningEffortLevel::Unknown)
        .collect();
    let fallback_default = if model.default_effort == ReasoningEffortLevel::Unknown {
        ReasoningEffortLevel::Medium
    } else {
        model.default_effort
    };
    if role.prefers_lowest_effort {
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
pub(super) fn is_same_used_elsewhere(
    entries: &[RoleModelEntryWire],
    exclude_slot: Option<usize>,
) -> bool {
    entries.iter().enumerate().any(|(idx, entry)| {
        exclude_slot != Some(idx) && matches!(entry, RoleModelEntryWire::SameAsConversation)
    })
}

#[must_use]
pub(super) fn is_specific_used_elsewhere(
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
pub(super) fn has_remaining_fallback_options(
    role: &ModelRoleDefaultDto,
    models: &[CuratedModelEntryDto],
    harnesses: &[ModelsSettingsHarnessDto],
) -> bool {
    if role.allow_same_as_conversation && !is_same_used_elsewhere(&role.entries, None) {
        return true;
    }
    models.iter().any(|model| {
        model.enabled
            && !model.undiscovered
            && is_harness_allowed(harnesses, &model.harness)
            && !is_specific_used_elsewhere(&role.entries, None, &model.harness, &model.id)
    })
}

#[must_use]
pub(super) fn set_slot_same_as_conversation(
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
pub(super) fn set_slot_specific_model(
    role: &ModelRoleDefaultDto,
    slot: usize,
    model: &CuratedModelEntryDto,
) -> Option<Vec<RoleModelEntryWire>> {
    if slot >= role.entries.len() {
        return None;
    }
    if is_specific_used_elsewhere(&role.entries, Some(slot), &model.harness, &model.id) {
        return None;
    }
    let current_effort = match role.entries.get(slot) {
        Some(RoleModelEntryWire::Specific {
            reasoning_effort, ..
        }) => Some(*reasoning_effort),
        _ => None,
    };
    let next_effort = current_effort
        .filter(|effort| model.supported_efforts.contains(effort))
        .unwrap_or_else(|| default_effort_for_role(role, model));
    let replacement = RoleModelEntryWire::Specific {
        harness: model.harness.clone(),
        model_id: model.id.clone(),
        reasoning_effort: next_effort,
    };
    if role.entries.get(slot) == Some(&replacement) {
        return None;
    }
    let mut next = role.entries.clone();
    next[slot] = replacement;
    Some(next)
}

#[must_use]
pub(super) fn set_slot_effort(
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
pub(super) fn append_same_as_conversation(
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
pub(super) fn append_specific_model(
    role: &ModelRoleDefaultDto,
    model: &CuratedModelEntryDto,
) -> Option<Vec<RoleModelEntryWire>> {
    if is_specific_used_elsewhere(&role.entries, None, &model.harness, &model.id) {
        return None;
    }
    let mut next = role.entries.clone();
    next.push(RoleModelEntryWire::Specific {
        harness: model.harness.clone(),
        model_id: model.id.clone(),
        reasoning_effort: default_effort_for_role(role, model),
    });
    Some(next)
}

#[must_use]
pub(super) fn reorder_role_entries(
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
pub(super) fn compute_drop_target_index(from_idx: usize, over_idx: usize, after: bool) -> usize {
    let mut target = if after { over_idx + 1 } else { over_idx };
    if from_idx < target {
        target = target.saturating_sub(1);
    }
    target
}

#[must_use]
pub(super) fn remove_role_entry(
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

#[cfg(test)]
mod tests {
    use beamshift_contracts::{
        CUSTOM_MODEL_FALLBACK_EFFORTS, CuratedModelEntryDto, HarnessId, ModelEntrySourceWire,
        ModelRoleDefaultDto, ModelRoleWire, ModelsSettingsHarnessDto, ReasoningEffortLevel,
        RoleModelEntryWire,
    };

    use super::{
        append_same_as_conversation, append_specific_model, compute_drop_target_index,
        default_effort_for_role, format_role_entry, has_remaining_fallback_options,
        remove_role_entry, reorder_role_entries, set_slot_effort, set_slot_same_as_conversation,
        set_slot_specific_model, supported_efforts_for_model,
    };

    fn catalog_model(
        harness: &str,
        id: &str,
        name: &str,
        enabled: bool,
        efforts: Vec<ReasoningEffortLevel>,
    ) -> Result<CuratedModelEntryDto, Box<dyn std::error::Error>> {
        let default_effort = efforts
            .last()
            .copied()
            .unwrap_or(ReasoningEffortLevel::Medium);
        Ok(CuratedModelEntryDto {
            harness: HarnessId::parse(harness)?,
            id: id.to_owned(),
            name: name.to_owned(),
            discovered_name: Some(name.to_owned()),
            display_name_override: None,
            provider: None,
            context: None,
            provider_override: None,
            context_override: None,
            default_effort,
            supported_efforts: efforts,
            source: ModelEntrySourceWire::Discovered,
            enabled,
            enabled_override: None,
            has_override: false,
            undiscovered: false,
        })
    }

    #[test]
    fn role_entry_mutations_enforce_uniqueness_non_empty_and_effort_defaults()
    -> Result<(), Box<dyn std::error::Error>> {
        let harness_a = HarnessId::parse("harness-a")?;
        let harness_b = HarnessId::parse("harness-b")?;
        let alpha = catalog_model(
            "harness-a",
            "model-alpha",
            "Model Alpha",
            true,
            vec![ReasoningEffortLevel::Low, ReasoningEffortLevel::High],
        )?;
        let beta = catalog_model(
            "harness-b",
            "model-beta",
            "Model Beta",
            false,
            vec![ReasoningEffortLevel::Medium, ReasoningEffortLevel::High],
        )?;
        let models = vec![alpha.clone(), beta.clone()];
        let harnesses = vec![
            ModelsSettingsHarnessDto {
                id: harness_a.clone(),
                display_name: String::from("Harness A"),
                short_label: String::from("HA"),
                allowed: true,
            },
            ModelsSettingsHarnessDto {
                id: harness_b.clone(),
                display_name: String::from("Harness B"),
                short_label: String::from("HB"),
                allowed: true,
            },
        ];

        let title_role = ModelRoleDefaultDto {
            role: ModelRoleWire::TitleGeneration,
            label: String::from("Title generation"),
            description: String::new(),
            allow_same_as_conversation: true,
            prefers_lowest_effort: true,
            entries: vec![RoleModelEntryWire::SameAsConversation],
        };
        let reviewer_role = ModelRoleDefaultDto {
            role: ModelRoleWire::CodeReviewer,
            label: String::from("Code Reviewer"),
            description: String::new(),
            allow_same_as_conversation: true,
            prefers_lowest_effort: false,
            entries: vec![RoleModelEntryWire::SameAsConversation],
        };
        assert_eq!(
            default_effort_for_role(&title_role, &alpha),
            ReasoningEffortLevel::Low
        );
        assert_eq!(
            default_effort_for_role(&reviewer_role, &alpha),
            ReasoningEffortLevel::High
        );

        let mut unknown_default_model = alpha.clone();
        unknown_default_model.supported_efforts.clear();
        unknown_default_model.default_effort = ReasoningEffortLevel::Unknown;
        assert_eq!(
            default_effort_for_role(&title_role, &unknown_default_model),
            ReasoningEffortLevel::Medium
        );

        let orchestrator = ModelRoleDefaultDto {
            role: ModelRoleWire::SessionOrchestrator,
            label: String::from("Session / Orchestrator"),
            description: String::new(),
            allow_same_as_conversation: false,
            prefers_lowest_effort: false,
            entries: vec![RoleModelEntryWire::Specific {
                harness: harness_a,
                model_id: String::from("model-alpha"),
                reasoning_effort: ReasoningEffortLevel::High,
            }],
        };
        assert_eq!(set_slot_same_as_conversation(&orchestrator, 0), None);
        assert_eq!(append_same_as_conversation(&orchestrator), None);
        assert_eq!(remove_role_entry(&orchestrator.entries, 0), None);
        assert!(!has_remaining_fallback_options(
            &orchestrator,
            &models,
            &harnesses
        ));

        assert!(has_remaining_fallback_options(
            &title_role,
            &models,
            &harnesses
        ));
        let added = append_specific_model(&title_role, &alpha).ok_or("expected append")?;
        assert_eq!(added.len(), 2);
        let updated_role = ModelRoleDefaultDto {
            entries: added,
            ..title_role
        };
        assert_eq!(append_specific_model(&updated_role, &alpha), None);

        let reordered =
            reorder_role_entries(&updated_role.entries, 1, 0).ok_or("expected reorder")?;
        assert!(matches!(reordered[0], RoleModelEntryWire::Specific { .. }));
        assert_eq!(reordered[1], RoleModelEntryWire::SameAsConversation);
        assert_eq!(compute_drop_target_index(0, 1, true), 1);
        assert_eq!(compute_drop_target_index(0, 1, false), 0);
        assert_eq!(compute_drop_target_index(1, 0, false), 0);
        assert_eq!(compute_drop_target_index(1, 0, true), 1);

        let removed = remove_role_entry(&reordered, 0).ok_or("expected remove")?;
        assert_eq!(removed, vec![RoleModelEntryWire::SameAsConversation]);
        assert_eq!(
            remove_role_entry(
                &[
                    RoleModelEntryWire::Unknown,
                    RoleModelEntryWire::SameAsConversation
                ],
                0
            ),
            Some(vec![RoleModelEntryWire::SameAsConversation])
        );

        let effort_changed = set_slot_effort(
            &ModelRoleDefaultDto {
                entries: reordered,
                ..updated_role.clone()
            },
            0,
            ReasoningEffortLevel::High,
        )
        .ok_or("expected effort update")?;
        assert!(matches!(
            effort_changed[0],
            RoleModelEntryWire::Specific {
                reasoning_effort: ReasoningEffortLevel::High,
                ..
            }
        ));

        let swapped = set_slot_specific_model(
            &ModelRoleDefaultDto {
                entries: effort_changed,
                ..updated_role
            },
            0,
            &beta,
        )
        .ok_or("expected model swap")?;
        let formatted = format_role_entry(&swapped[0], &models, &harnesses);
        assert_eq!(formatted.primary, "Model Beta");
        assert_eq!(formatted.effort, Some("High"));
        assert!(formatted.hidden);
        assert_eq!(formatted.aria_summary(), "Model Beta High, Hidden");

        assert_eq!(
            supported_efforts_for_model(&harness_b, "missing-model", &models),
            CUSTOM_MODEL_FALLBACK_EFFORTS.to_vec()
        );
        let uncataloged = format_role_entry(
            &RoleModelEntryWire::Specific {
                harness: harness_b,
                model_id: String::from("missing-model"),
                reasoning_effort: ReasoningEffortLevel::None,
            },
            &models,
            &harnesses,
        );
        assert!(uncataloged.hidden);
        assert_eq!(uncataloged.aria_summary(), "missing-model None, Hidden");
        Ok(())
    }
}
