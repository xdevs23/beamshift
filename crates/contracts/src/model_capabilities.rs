// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::llm::{
    CapabilityFeature, Currency, GenerationNeeds, Modality, ModelCapabilities, ModelPricing,
    MoneyAmount, PICOS_PER_UNIT, RequestKind, WireFormat,
};
use crate::model_roles::ModelRoleWire;

const TOKENS_PER_MILLION: u64 = 1_000_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelPricingSummaryDto {
    pub currency: Currency,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_per_million: Option<MoneyAmount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_per_million: Option<MoneyAmount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_per_million: Option<MoneyAmount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per_request: Option<MoneyAmount>,
}

impl ModelPricingSummaryDto {
    #[must_use]
    pub fn from_model_pricing(pricing: &ModelPricing) -> Self {
        Self {
            currency: pricing.currency,
            input_per_million: pricing
                .input_per_token
                .and_then(|rate| rate.checked_mul_count(TOKENS_PER_MILLION).ok()),
            output_per_million: pricing
                .output_per_token
                .and_then(|rate| rate.checked_mul_count(TOKENS_PER_MILLION).ok()),
            cached_input_per_million: pricing
                .cached_input_per_token
                .and_then(|rate| rate.checked_mul_count(TOKENS_PER_MILLION).ok()),
            per_request: pricing.per_request,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCapabilitiesDto {
    #[serde(default)]
    pub input_modalities: BTreeSet<Modality>,
    #[serde(default)]
    pub output_modalities: BTreeSet<Modality>,
    #[serde(default)]
    pub request_kinds: BTreeSet<RequestKind>,
    #[serde(default)]
    pub supported_wire_formats: BTreeSet<WireFormat>,
    #[serde(default)]
    pub features: BTreeSet<CapabilityFeature>,
    #[serde(default)]
    pub priced: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_images_per_request: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_images_and_documents_per_request: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_image_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_pdf_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_pdf_pages: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_request_media_bytes: Option<u64>,
}

impl ModelCapabilitiesDto {
    #[must_use]
    pub fn from_model_capabilities(caps: &ModelCapabilities) -> Self {
        Self {
            input_modalities: caps.input_modalities.clone(),
            output_modalities: caps.output_modalities.clone(),
            request_kinds: caps.request_kinds.clone(),
            supported_wire_formats: caps.supported_wire_formats.clone(),
            features: caps.features.clone(),
            priced: caps.priced,
            context_window: caps.context_window,
            max_output_tokens: caps.max_output_tokens,
            max_images_per_request: caps.max_images_per_request,
            max_images_and_documents_per_request: caps.max_images_and_documents_per_request,
            max_image_bytes: caps.max_image_bytes,
            max_pdf_bytes: caps.max_pdf_bytes,
            max_pdf_pages: caps.max_pdf_pages,
            max_request_media_bytes: caps.max_request_media_bytes,
        }
    }

    #[must_use]
    pub fn to_model_capabilities(&self) -> ModelCapabilities {
        let mut input_modalities = self.input_modalities.clone();
        if self.features.contains(&CapabilityFeature::NativePdf) {
            input_modalities.extend([Modality::Document]);
        }
        ModelCapabilities {
            input_modalities,
            output_modalities: self.output_modalities.clone(),
            request_kinds: self.request_kinds.clone(),
            supported_wire_formats: self.supported_wire_formats.clone(),
            features: self.features.clone(),
            priced: self.priced,
            specializations: BTreeSet::new(),
            context_window: self.context_window,
            max_output_tokens: self.max_output_tokens,
            max_images_per_request: self.max_images_per_request,
            max_images_and_documents_per_request: self.max_images_and_documents_per_request,
            max_image_bytes: self.max_image_bytes,
            max_pdf_bytes: self.max_pdf_bytes,
            max_pdf_pages: self.max_pdf_pages,
            max_request_media_bytes: self.max_request_media_bytes,
            max_message_text: None,
        }
    }

    #[must_use]
    pub fn supports_tool_calls(&self) -> bool {
        self.features.contains(&CapabilityFeature::ToolCalls)
    }

    #[must_use]
    pub fn supports_structured_output(&self) -> bool {
        self.features.contains(&CapabilityFeature::StructuredOutput)
    }

    #[must_use]
    pub fn supports_reasoning(&self) -> bool {
        self.features.contains(&CapabilityFeature::Reasoning)
    }

    #[must_use]
    pub fn supports_vision(&self) -> bool {
        self.input_modalities.contains(&Modality::Image)
    }

    #[must_use]
    pub fn supports_pdf(&self) -> bool {
        self.features.contains(&CapabilityFeature::NativePdf)
    }

    #[must_use]
    pub fn supports_audio(&self) -> bool {
        self.input_modalities.contains(&Modality::Audio)
    }

    #[must_use]
    pub fn supports_prompt_caching(&self) -> bool {
        self.features.contains(&CapabilityFeature::PromptCaching)
    }

    #[must_use]
    pub fn default_cli_harness(supports_reasoning: bool) -> Self {
        let mut features = BTreeSet::from([
            CapabilityFeature::ToolCalls,
            CapabilityFeature::StructuredOutput,
        ]);
        if supports_reasoning {
            features.extend([CapabilityFeature::Reasoning]);
        }
        Self {
            input_modalities: BTreeSet::from([Modality::Text, Modality::Image]),
            output_modalities: BTreeSet::from([Modality::Text]),
            request_kinds: BTreeSet::from([RequestKind::Chat]),
            supported_wire_formats: BTreeSet::new(),
            features,
            priced: false,
            context_window: None,
            max_output_tokens: None,
            max_images_per_request: None,
            max_images_and_documents_per_request: None,
            max_image_bytes: None,
            max_pdf_bytes: None,
            max_pdf_pages: None,
            max_request_media_bytes: None,
        }
    }

    #[must_use]
    pub fn is_decision_only(&self) -> bool {
        self.request_kinds.contains(&RequestKind::Decision)
            && !self.request_kinds.contains(&RequestKind::Chat)
    }

    #[must_use]
    pub fn satisfies(&self, needs: &GenerationNeeds) -> bool {
        needs.is_satisfied_by(&self.to_model_capabilities())
    }
}

#[must_use]
pub fn chat_generation_needs() -> GenerationNeeds {
    GenerationNeeds {
        requests: BTreeSet::from([RequestKind::Chat]),
        outputs: BTreeSet::from([Modality::Text]),
        extra_inputs: BTreeSet::new(),
        tool_calls: false,
        structured_output: false,
        priced: false,
        specialization: None,
    }
}

#[must_use]
pub fn decision_generation_needs() -> GenerationNeeds {
    GenerationNeeds {
        requests: BTreeSet::from([RequestKind::Decision]),
        outputs: BTreeSet::from([Modality::Text]),
        extra_inputs: BTreeSet::new(),
        tool_calls: false,
        structured_output: false,
        priced: false,
        specialization: None,
    }
}

#[must_use]
pub fn role_generation_needs(role: ModelRoleWire) -> GenerationNeeds {
    let tool_calls = match role {
        ModelRoleWire::SessionOrchestrator
        | ModelRoleWire::Implementer
        | ModelRoleWire::LowLevelEngineering
        | ModelRoleWire::CodeReviewer
        | ModelRoleWire::Security
        | ModelRoleWire::Designer
        | ModelRoleWire::Copywriter
        | ModelRoleWire::QuickMechanical => true,
        ModelRoleWire::TitleGeneration | ModelRoleWire::Unknown => false,
    };
    GenerationNeeds {
        requests: BTreeSet::from([RequestKind::Chat]),
        outputs: BTreeSet::from([Modality::Text]),
        extra_inputs: BTreeSet::new(),
        tool_calls,
        structured_output: false,
        priced: false,
        specialization: None,
    }
}

#[must_use]
pub fn format_context_window(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        let millions = tokens / 1_000_000;
        let hundred_thousands = (tokens % 1_000_000) / 100_000;
        if hundred_thousands == 0 {
            format!("{millions}M")
        } else {
            format!("{millions}.{hundred_thousands}M")
        }
    } else if tokens >= 1_000 {
        let thousands = tokens / 1_000;
        format!("{thousands}K")
    } else {
        tokens.to_string()
    }
}

fn currency_symbol(currency: Currency) -> &'static str {
    match currency {
        Currency::Usd => "$",
        Currency::Eur => "€",
        Currency::Gbp => "£",
        Currency::Jpy => "¥",
        Currency::Credits => "",
    }
}

fn format_compact_money(currency: Currency, amount: MoneyAmount) -> String {
    let picos = amount.as_picos().max(0);
    if picos == 0 {
        return format!("{}0", currency_symbol(currency));
    }
    let unit = PICOS_PER_UNIT;
    let whole = picos / unit;
    let frac_picos = picos % unit;
    let symbol = currency_symbol(currency);
    let suffix = if currency == Currency::Credits {
        " cr"
    } else {
        ""
    };
    if frac_picos == 0 {
        return format!("{symbol}{whole}{suffix}");
    }
    if whole == 0 {
        let ten_thousandths = (frac_picos * 10_000 + (unit / 2)) / unit;
        if ten_thousandths == 0 {
            return format!("<{symbol}0.0001{suffix}");
        }
        if ten_thousandths >= 10_000 {
            return format!("{symbol}1{suffix}");
        }
        let frac_str = format!("{ten_thousandths:04}");
        let trimmed = frac_str.trim_end_matches('0');
        return format!("{symbol}0.{trimmed}{suffix}");
    }
    let hundredths = (frac_picos * 100 + (unit / 2)) / unit;
    if hundredths == 0 {
        return format!("{symbol}{whole}{suffix}");
    }
    if hundredths >= 100 {
        return format!("{symbol}{}{suffix}", whole + 1);
    }
    let frac_str = format!("{hundredths:02}");
    let trimmed = frac_str.trim_end_matches('0');
    format!("{symbol}{whole}.{trimmed}{suffix}")
}

#[must_use]
pub fn format_pricing_per_million(pricing: &ModelPricingSummaryDto) -> Option<String> {
    match (pricing.input_per_million, pricing.output_per_million) {
        (Some(input), Some(output)) => {
            if input.as_picos() == 0 && output.as_picos() == 0 {
                Some(String::from("Free"))
            } else {
                Some(format!(
                    "{} / {}",
                    format_compact_money(pricing.currency, input),
                    format_compact_money(pricing.currency, output)
                ))
            }
        }
        (Some(input), None) => Some(format!(
            "{} in",
            format_compact_money(pricing.currency, input)
        )),
        (None, Some(output)) => Some(format!(
            "{} out",
            format_compact_money(pricing.currency, output)
        )),
        (None, None) => pricing
            .per_request
            .map(|req| format!("{}/req", format_compact_money(pricing.currency, req))),
    }
}

#[cfg(test)]
#[path = "model_capabilities_tests.rs"]
mod tests;
