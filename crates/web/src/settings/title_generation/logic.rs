// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    DisabledCatalogModelDto, HarnessConsentEntryDto, HarnessId, ManagerModelDto,
    SetTitleGenerationSettingsRequest, TitleGenerationTargetDto, normalize_custom_model_slug,
};

#[derive(Clone, Copy)]
pub struct TitleCatalogPolicy<'a> {
    pub catalog_models: &'a [ManagerModelDto],
    pub disabled_models: &'a [DisabledCatalogModelDto],
    pub allowed_harnesses: &'a [HarnessId],
    pub catalog_loaded: bool,
    pub enforce_allowlist: bool,
}

impl TitleCatalogPolicy<'_> {
    fn is_in_catalog(&self, harness: &HarnessId, model_id: &str) -> bool {
        self.catalog_models
            .iter()
            .any(|model| model.harness == *harness && model.id == model_id)
    }

    fn is_disabled(&self, harness: &HarnessId, model_id: &str) -> bool {
        self.disabled_models
            .iter()
            .any(|entry| entry.harness == *harness && entry.id == model_id)
    }

    pub fn is_model_blocked(&self, harness: &HarnessId, model_id: &str) -> bool {
        if !self.catalog_loaded {
            return false;
        }
        if self.is_in_catalog(harness, model_id) {
            return false;
        }
        self.enforce_allowlist || self.is_disabled(harness, model_id)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TitleGenMode {
    #[default]
    SameAsConversation,
    SpecificModel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TitleGenDraftError {
    MissingHarness,
    HarnessNotAllowed,
    MissingModel,
    InvalidCustomModel,
    ModelNotAllowed,
}

impl TitleGenDraftError {
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::MissingHarness => "Select an allowed harness.",
            Self::HarnessNotAllowed => {
                "Selected harness is blocked. Allow it above or pick another harness."
            }
            Self::MissingModel => "Select an enabled model.",
            Self::InvalidCustomModel => {
                "Custom model slug must be non-empty, contain no spaces or control characters, and not start with '-'."
            }
            Self::ModelNotAllowed => {
                "Selected model is disabled or not allowed by Models settings. Enable it in Models or pick another model."
            }
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TitleGenDraft {
    pub mode: TitleGenMode,
    pub harness: Option<HarnessId>,
    pub use_custom_model: bool,
    pub catalog_model: Option<String>,
    pub custom_model: String,
}

impl TitleGenDraft {
    #[must_use]
    pub fn from_saved(
        saved: Option<&TitleGenerationTargetDto>,
        policy: &TitleCatalogPolicy<'_>,
    ) -> Self {
        match saved {
            None => {
                let harness = policy.allowed_harnesses.first().cloned();
                let catalog_model = harness.as_ref().and_then(|id| {
                    policy
                        .catalog_models
                        .iter()
                        .find(|model| model.harness == *id)
                        .map(|model| model.id.clone())
                });
                let use_custom_model =
                    policy.catalog_loaded && !policy.enforce_allowlist && catalog_model.is_none();
                Self {
                    mode: TitleGenMode::SameAsConversation,
                    harness,
                    use_custom_model,
                    catalog_model,
                    custom_model: String::new(),
                }
            }
            Some(target) => {
                let harness_allowed = policy.allowed_harnesses.contains(&target.harness);
                let matches_catalog = policy.catalog_loaded
                    && harness_allowed
                    && policy.is_in_catalog(&target.harness, &target.model);
                let is_blocked =
                    harness_allowed && policy.is_model_blocked(&target.harness, &target.model);
                let treat_as_custom = policy.catalog_loaded
                    && harness_allowed
                    && !matches_catalog
                    && !policy.enforce_allowlist
                    && !is_blocked;
                if treat_as_custom {
                    let first_catalog = policy
                        .catalog_models
                        .iter()
                        .find(|model| model.harness == target.harness)
                        .map(|model| model.id.clone());
                    Self {
                        mode: TitleGenMode::SpecificModel,
                        harness: Some(target.harness.clone()),
                        use_custom_model: true,
                        catalog_model: first_catalog,
                        custom_model: target.model.clone(),
                    }
                } else {
                    Self {
                        mode: TitleGenMode::SpecificModel,
                        harness: Some(target.harness.clone()),
                        use_custom_model: false,
                        catalog_model: Some(target.model.clone()),
                        custom_model: String::new(),
                    }
                }
            }
        }
    }

    pub fn switch_to_specific_model(&mut self, policy: &TitleCatalogPolicy<'_>) {
        self.mode = TitleGenMode::SpecificModel;
        let current_allowed = self
            .harness
            .as_ref()
            .is_some_and(|id| policy.allowed_harnesses.contains(id));
        if !current_allowed && let Some(first) = policy.allowed_harnesses.first().cloned() {
            self.select_harness(first, policy);
        } else if policy.enforce_allowlist && self.use_custom_model {
            self.use_custom_model = false;
            self.custom_model.clear();
        }
    }

    pub fn select_harness(&mut self, harness: HarnessId, policy: &TitleCatalogPolicy<'_>) {
        let first_catalog = policy
            .catalog_models
            .iter()
            .find(|model| model.harness == harness)
            .map(|model| model.id.clone());
        self.harness = Some(harness);
        self.use_custom_model =
            policy.catalog_loaded && !policy.enforce_allowlist && first_catalog.is_none();
        self.catalog_model = first_catalog;
        self.custom_model.clear();
    }

    pub fn select_catalog_model(&mut self, model_id: String) {
        self.catalog_model = Some(model_id);
        self.use_custom_model = false;
    }

    pub const fn select_custom_model(&mut self) {
        self.use_custom_model = true;
    }

    #[must_use]
    pub fn active_model_id(&self) -> Option<&str> {
        let raw = if self.use_custom_model {
            self.custom_model.trim()
        } else {
            self.catalog_model.as_deref().map_or("", str::trim)
        };
        (!raw.is_empty()).then_some(raw)
    }

    #[must_use]
    pub fn is_selected_model_blocked(&self, policy: &TitleCatalogPolicy<'_>) -> bool {
        if self.mode != TitleGenMode::SpecificModel {
            return false;
        }
        let Some(harness) = self.harness.as_ref() else {
            return false;
        };
        if !policy.allowed_harnesses.contains(harness) {
            return false;
        }
        let Some(model_id) = self.active_model_id() else {
            return false;
        };
        policy.is_model_blocked(harness, model_id)
    }

    #[must_use]
    pub fn is_dirty(&self, saved: Option<&TitleGenerationTargetDto>) -> bool {
        match (self.mode, saved) {
            (TitleGenMode::SameAsConversation, None) => false,
            (TitleGenMode::SameAsConversation, Some(_)) | (TitleGenMode::SpecificModel, None) => {
                true
            }
            (TitleGenMode::SpecificModel, Some(existing)) => {
                let draft_model = if self.use_custom_model {
                    self.custom_model.trim()
                } else {
                    self.catalog_model.as_deref().unwrap_or("")
                };
                self.harness.as_ref() != Some(&existing.harness) || draft_model != existing.model
            }
        }
    }

    pub fn build_request(
        &self,
        policy: &TitleCatalogPolicy<'_>,
    ) -> Result<SetTitleGenerationSettingsRequest, TitleGenDraftError> {
        if self.mode == TitleGenMode::SameAsConversation {
            return Ok(SetTitleGenerationSettingsRequest { target: None });
        }
        let Some(harness) = self.harness.as_ref() else {
            return Err(TitleGenDraftError::MissingHarness);
        };
        if !policy.allowed_harnesses.contains(harness) {
            return Err(TitleGenDraftError::HarnessNotAllowed);
        }
        if self.use_custom_model && policy.enforce_allowlist {
            return Err(TitleGenDraftError::ModelNotAllowed);
        }
        let model = if self.use_custom_model {
            let trimmed = self.custom_model.trim();
            if trimmed.is_empty() {
                return Err(TitleGenDraftError::MissingModel);
            }
            resolve_model_for_harness(policy, harness, &self.custom_model)?
        } else {
            let Some(selected) = self
                .catalog_model
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            else {
                return Err(TitleGenDraftError::MissingModel);
            };
            resolve_model_for_harness(policy, harness, selected)?
        };
        Ok(SetTitleGenerationSettingsRequest {
            target: Some(TitleGenerationTargetDto {
                harness: harness.clone(),
                model,
            }),
        })
    }
}

fn resolve_model_for_harness(
    policy: &TitleCatalogPolicy<'_>,
    harness: &HarnessId,
    raw_model: &str,
) -> Result<String, TitleGenDraftError> {
    if let Some(found) = policy
        .catalog_models
        .iter()
        .find(|entry| entry.harness == *harness && entry.id == raw_model)
    {
        return Ok(found.id.clone());
    }
    let slug =
        normalize_custom_model_slug(raw_model).ok_or(TitleGenDraftError::InvalidCustomModel)?;
    if let Some(found) = policy
        .catalog_models
        .iter()
        .find(|entry| entry.harness == *harness && entry.id == slug)
    {
        return Ok(found.id.clone());
    }
    if policy.is_model_blocked(harness, slug) {
        return Err(TitleGenDraftError::ModelNotAllowed);
    }
    Ok(slug.to_owned())
}

#[must_use]
pub fn allowed_harness_ids(entries: &[HarnessConsentEntryDto]) -> Vec<HarnessId> {
    entries
        .iter()
        .filter(|entry| !entry.nonfree || entry.allowed)
        .map(|entry| entry.harness.clone())
        .collect()
}

#[must_use]
pub fn models_for_harness<'a>(
    catalog_models: &'a [ManagerModelDto],
    harness: &HarnessId,
) -> Vec<&'a ManagerModelDto> {
    catalog_models
        .iter()
        .filter(|model| model.harness == *harness)
        .collect()
}
