// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;

pub use beamshift_contracts::HarnessId;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TitleGenerationOverride {
    pub harness: HarnessId,
    pub model: String,
}

pub trait TitleGenerationSettingsStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    fn get_title_generation_override(&self)
    -> Result<Option<TitleGenerationOverride>, Self::Error>;

    fn set_title_generation_override(
        &self,
        target: Option<&TitleGenerationOverride>,
    ) -> Result<(), Self::Error>;
}
