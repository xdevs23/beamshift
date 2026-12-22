// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    HarnessConsentEntryDto, HarnessId, ManagerModelDto, SetTitleGenerationSettingsRequest,
    TitleGenerationTargetDto, normalize_custom_model_slug,
};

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
}

impl TitleGenDraftError {
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::MissingHarness => "Select an allowed harness.",
            Self::HarnessNotAllowed => {
                "Selected harness is blocked. Allow it above or pick another harness."
            }
            Self::MissingModel => "Select a model or enter a custom model slug.",
            Self::InvalidCustomModel => {
                "Custom model slug must be non-empty, contain no spaces or control characters, and not start with '-'."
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
        catalog_models: &[ManagerModelDto],
        allowed_harnesses: &[HarnessId],
        catalog_loaded: bool,
    ) -> Self {
        match saved {
            None => {
                let harness = allowed_harnesses.first().cloned();
                let catalog_model = harness.as_ref().and_then(|id| {
                    catalog_models
                        .iter()
                        .find(|model| model.harness == *id)
                        .map(|model| model.id.clone())
                });
                let use_custom_model = catalog_loaded && catalog_model.is_none();
                Self {
                    mode: TitleGenMode::SameAsConversation,
                    harness,
                    use_custom_model,
                    catalog_model,
                    custom_model: String::new(),
                }
            }
            Some(target) => {
                let harness_allowed = allowed_harnesses.contains(&target.harness);
                let matches_catalog = catalog_loaded
                    && harness_allowed
                    && catalog_models
                        .iter()
                        .any(|model| model.harness == target.harness && model.id == target.model);
                let treat_as_custom = catalog_loaded && harness_allowed && !matches_catalog;
                if treat_as_custom {
                    let first_catalog = catalog_models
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

    pub fn switch_to_specific_model(
        &mut self,
        allowed_harnesses: &[HarnessId],
        catalog_models: &[ManagerModelDto],
        catalog_loaded: bool,
    ) {
        self.mode = TitleGenMode::SpecificModel;
        let current_allowed = self
            .harness
            .as_ref()
            .is_some_and(|id| allowed_harnesses.contains(id));
        if !current_allowed && let Some(first) = allowed_harnesses.first().cloned() {
            self.select_harness(first, catalog_models, catalog_loaded);
        }
    }

    pub fn select_harness(
        &mut self,
        harness: HarnessId,
        catalog_models: &[ManagerModelDto],
        catalog_loaded: bool,
    ) {
        let first_catalog = catalog_models
            .iter()
            .find(|model| model.harness == harness)
            .map(|model| model.id.clone());
        self.harness = Some(harness);
        self.use_custom_model = catalog_loaded && first_catalog.is_none();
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
        allowed_harnesses: &[HarnessId],
        catalog_models: &[ManagerModelDto],
    ) -> Result<SetTitleGenerationSettingsRequest, TitleGenDraftError> {
        if self.mode == TitleGenMode::SameAsConversation {
            return Ok(SetTitleGenerationSettingsRequest { target: None });
        }
        let Some(harness) = self.harness.as_ref() else {
            return Err(TitleGenDraftError::MissingHarness);
        };
        if !allowed_harnesses.contains(harness) {
            return Err(TitleGenDraftError::HarnessNotAllowed);
        }
        let model = if self.use_custom_model {
            let trimmed = self.custom_model.trim();
            if trimmed.is_empty() {
                return Err(TitleGenDraftError::MissingModel);
            }
            resolve_model_for_harness(catalog_models, harness, &self.custom_model)?
        } else {
            let Some(selected) = self
                .catalog_model
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            else {
                return Err(TitleGenDraftError::MissingModel);
            };
            resolve_model_for_harness(catalog_models, harness, selected)?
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
    catalog_models: &[ManagerModelDto],
    harness: &HarnessId,
    raw_model: &str,
) -> Result<String, TitleGenDraftError> {
    if let Some(found) = catalog_models
        .iter()
        .find(|entry| entry.harness == *harness && entry.id == raw_model)
    {
        return Ok(found.id.clone());
    }
    let slug =
        normalize_custom_model_slug(raw_model).ok_or(TitleGenDraftError::InvalidCustomModel)?;
    if let Some(found) = catalog_models
        .iter()
        .find(|entry| entry.harness == *harness && entry.id == slug)
    {
        return Ok(found.id.clone());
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
