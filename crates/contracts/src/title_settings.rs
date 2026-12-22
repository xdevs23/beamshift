// SPDX-License-Identifier: AGPL-3.0-only

use serde::{Deserialize, Deserializer, Serialize};

use crate::HarnessId;

fn deserialize_required_option<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TitleGenerationTargetDto {
    pub harness: HarnessId,
    pub model: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TitleGenerationSettingsResponse {
    pub target: Option<TitleGenerationTargetDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetTitleGenerationSettingsRequest {
    #[serde(deserialize_with = "deserialize_required_option")]
    pub target: Option<TitleGenerationTargetDto>,
}

#[cfg(test)]
mod tests {
    use super::{
        SetTitleGenerationSettingsRequest, TitleGenerationSettingsResponse,
        TitleGenerationTargetDto,
    };
    use crate::{ChangeTopic, HarnessId};

    #[test]
    fn title_generation_settings_round_trip_and_reject_missing_target_field()
    -> Result<(), Box<dyn std::error::Error>> {
        let cleared: SetTitleGenerationSettingsRequest =
            serde_json::from_str(r#"{"target": null}"#)?;
        assert_eq!(cleared.target, None);

        let missing_field = serde_json::from_str::<SetTitleGenerationSettingsRequest>("{}");
        assert!(missing_field.is_err());

        let pi = HarnessId::parse("pi")?;
        let response = TitleGenerationSettingsResponse {
            target: Some(TitleGenerationTargetDto {
                harness: pi,
                model: String::from("pi-compact"),
            }),
        };
        let encoded = serde_json::to_string(&response)?;
        let decoded: TitleGenerationSettingsResponse = serde_json::from_str(&encoded)?;
        assert_eq!(decoded, response);

        let topic_json = serde_json::to_string(&ChangeTopic::TitleSettings)?;
        assert_eq!(topic_json, "\"title-settings\"");
        assert_eq!(
            serde_json::from_str::<ChangeTopic>(&topic_json)?,
            ChangeTopic::TitleSettings
        );
        Ok(())
    }
}
