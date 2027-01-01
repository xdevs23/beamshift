// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use super::modality::{Modality, RequestKind, WireFormat};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextUnitParseError {
    pub raw: String,
}

impl fmt::Display for TextUnitParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown text unit: {}", self.raw)
    }
}

impl Error for TextUnitParseError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextUnit {
    Characters,
    Bytes,
    Tokens,
}

impl TextUnit {
    pub const ALL: &'static [Self] = &[Self::Characters, Self::Bytes, Self::Tokens];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Characters => "characters",
            Self::Bytes => "bytes",
            Self::Tokens => "tokens",
        }
    }
}

impl fmt::Display for TextUnit {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for TextUnit {
    type Err = TextUnitParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "characters" => Ok(Self::Characters),
            "bytes" => Ok(Self::Bytes),
            "tokens" => Ok(Self::Tokens),
            other => Err(TextUnitParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MessageTextLimit {
    pub value: u64,
    pub unit: TextUnit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityFeatureParseError {
    pub raw: String,
}

impl fmt::Display for CapabilityFeatureParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown capability feature: {}", self.raw)
    }
}

impl Error for CapabilityFeatureParseError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityFeature {
    ToolCalls,
    StructuredOutput,
    Reasoning,
    NativePdf,
    PromptCaching,
}

impl CapabilityFeature {
    pub const ALL: &'static [Self] = &[
        Self::ToolCalls,
        Self::StructuredOutput,
        Self::Reasoning,
        Self::NativePdf,
        Self::PromptCaching,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ToolCalls => "tool_calls",
            Self::StructuredOutput => "structured_output",
            Self::Reasoning => "reasoning",
            Self::NativePdf => "native_pdf",
            Self::PromptCaching => "prompt_caching",
        }
    }
}

impl fmt::Display for CapabilityFeature {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for CapabilityFeature {
    type Err = CapabilityFeatureParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "tool_calls" => Ok(Self::ToolCalls),
            "structured_output" => Ok(Self::StructuredOutput),
            "reasoning" => Ok(Self::Reasoning),
            "native_pdf" => Ok(Self::NativePdf),
            "prompt_caching" => Ok(Self::PromptCaching),
            other => Err(CapabilityFeatureParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilitySourceParseError {
    pub raw: String,
}

impl fmt::Display for CapabilitySourceParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown capability source: {}", self.raw)
    }
}

impl Error for CapabilitySourceParseError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilitySource {
    Fetched,
    Inferred,
    Declared,
    Learned,
    WireFormat,
}

impl CapabilitySource {
    pub const ALL: &'static [Self] = &[
        Self::Fetched,
        Self::Inferred,
        Self::Declared,
        Self::Learned,
        Self::WireFormat,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fetched => "fetched",
            Self::Inferred => "inferred",
            Self::Declared => "declared",
            Self::Learned => "learned",
            Self::WireFormat => "wire_format",
        }
    }
}

impl fmt::Display for CapabilitySource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for CapabilitySource {
    type Err = CapabilitySourceParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "fetched" => Ok(Self::Fetched),
            "inferred" => Ok(Self::Inferred),
            "declared" => Ok(Self::Declared),
            "learned" => Ok(Self::Learned),
            "wire_format" => Ok(Self::WireFormat),
            other => Err(CapabilitySourceParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSpecializationParseError {
    pub raw: String,
}

impl fmt::Display for ModelSpecializationParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown model specialization: {}", self.raw)
    }
}

impl Error for ModelSpecializationParseError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelSpecialization {
    General,
    Coding,
    Reasoning,
    Fast,
    Embedding,
    Audio,
    Decision,
}

impl ModelSpecialization {
    pub const ALL: &'static [Self] = &[
        Self::General,
        Self::Coding,
        Self::Reasoning,
        Self::Fast,
        Self::Embedding,
        Self::Audio,
        Self::Decision,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::General => "general",
            Self::Coding => "coding",
            Self::Reasoning => "reasoning",
            Self::Fast => "fast",
            Self::Embedding => "embedding",
            Self::Audio => "audio",
            Self::Decision => "decision",
        }
    }
}

impl fmt::Display for ModelSpecialization {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for ModelSpecialization {
    type Err = ModelSpecializationParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "general" => Ok(Self::General),
            "coding" => Ok(Self::Coding),
            "reasoning" => Ok(Self::Reasoning),
            "fast" => Ok(Self::Fast),
            "embedding" => Ok(Self::Embedding),
            "audio" => Ok(Self::Audio),
            "decision" => Ok(Self::Decision),
            other => Err(ModelSpecializationParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCapabilities {
    pub input_modalities: BTreeSet<Modality>,
    pub output_modalities: BTreeSet<Modality>,
    pub request_kinds: BTreeSet<RequestKind>,
    pub supported_wire_formats: BTreeSet<WireFormat>,
    pub features: BTreeSet<CapabilityFeature>,
    pub priced: bool,
    pub specializations: BTreeSet<ModelSpecialization>,
    pub context_window: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub max_images_per_request: Option<u32>,
    pub max_images_and_documents_per_request: Option<u32>,
    pub max_image_bytes: Option<u64>,
    pub max_pdf_bytes: Option<u64>,
    pub max_pdf_pages: Option<u32>,
    pub max_request_media_bytes: Option<u64>,
    pub max_message_text: Option<MessageTextLimit>,
}

impl ModelCapabilities {
    #[must_use]
    pub fn supports(&self, feature: CapabilityFeature) -> bool {
        self.features.contains(&feature)
    }

    pub fn set_feature(&mut self, feature: CapabilityFeature, enabled: bool) {
        if enabled {
            let _inserted: bool = self.features.insert(feature);
        } else {
            let _removed: bool = self.features.remove(&feature);
        }
    }

    #[must_use]
    pub fn supports_tool_calls(&self) -> bool {
        self.supports(CapabilityFeature::ToolCalls)
    }

    #[must_use]
    pub fn supports_structured_output(&self) -> bool {
        self.supports(CapabilityFeature::StructuredOutput)
    }

    #[must_use]
    pub fn supports_reasoning(&self) -> bool {
        self.supports(CapabilityFeature::Reasoning)
    }

    #[must_use]
    pub fn supports_native_pdf(&self) -> bool {
        self.supports(CapabilityFeature::NativePdf)
    }

    #[must_use]
    pub fn supports_prompt_caching(&self) -> bool {
        self.supports(CapabilityFeature::PromptCaching)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenerationNeeds {
    pub requests: BTreeSet<RequestKind>,
    pub outputs: BTreeSet<Modality>,
    pub extra_inputs: BTreeSet<Modality>,
    pub tool_calls: bool,
    pub structured_output: bool,
    pub priced: bool,
    pub specialization: Option<ModelSpecialization>,
}

impl GenerationNeeds {
    #[must_use]
    pub fn is_satisfied_by(&self, capabilities: &ModelCapabilities) -> bool {
        for kind in &self.requests {
            if !capabilities.request_kinds.contains(kind) {
                return false;
            }
            for intrinsic in kind.intrinsic_inputs() {
                if !capabilities.input_modalities.contains(intrinsic) {
                    return false;
                }
            }
            if !capabilities
                .output_modalities
                .contains(&kind.output_modality())
            {
                return false;
            }
        }
        if !self.outputs.is_subset(&capabilities.output_modalities) {
            return false;
        }
        if !self.extra_inputs.is_subset(&capabilities.input_modalities) {
            return false;
        }
        if self.tool_calls && !capabilities.supports_tool_calls() {
            return false;
        }
        if self.structured_output && !capabilities.supports_structured_output() {
            return false;
        }
        if self.priced && !capabilities.priced {
            return false;
        }
        if let Some(specialization) = self.specialization
            && !capabilities.specializations.contains(&specialization)
        {
            return false;
        }
        true
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeclaredCapabilities {
    pub input_modalities: Option<BTreeSet<Modality>>,
    pub output_modalities: Option<BTreeSet<Modality>>,
    pub request_kinds: Option<BTreeSet<RequestKind>>,
    pub supported_wire_formats: Option<BTreeSet<WireFormat>>,
    pub supports_tool_calls: Option<bool>,
    pub supports_structured_output: Option<bool>,
    pub supports_reasoning: Option<bool>,
    pub supports_native_pdf: Option<bool>,
    pub supports_prompt_caching: Option<bool>,
    pub priced: Option<bool>,
    pub specializations: Option<BTreeSet<ModelSpecialization>>,
    pub context_window: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub max_images_per_request: Option<u32>,
    pub max_images_and_documents_per_request: Option<u32>,
    pub max_image_bytes: Option<u64>,
    pub max_pdf_bytes: Option<u64>,
    pub max_pdf_pages: Option<u32>,
    pub max_request_media_bytes: Option<u64>,
    pub max_message_text: Option<MessageTextLimit>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogCapabilityRecord {
    pub source: CapabilitySource,
    pub capabilities: ModelCapabilities,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LearnedCapabilityLimits {
    pub excluded_input_modalities: BTreeSet<Modality>,
    pub excluded_output_modalities: BTreeSet<Modality>,
    pub disabled_features: BTreeSet<CapabilityFeature>,
    pub context_window: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub max_images_per_request: Option<u32>,
    pub max_images_and_documents_per_request: Option<u32>,
    pub max_image_bytes: Option<u64>,
    pub max_pdf_bytes: Option<u64>,
    pub max_pdf_pages: Option<u32>,
    pub max_request_media_bytes: Option<u64>,
    pub max_message_text: Option<MessageTextLimit>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilitySources {
    pub input_modalities: CapabilitySource,
    pub output_modalities: CapabilitySource,
    pub request_kinds: CapabilitySource,
    pub supported_wire_formats: CapabilitySource,
    pub supports_tool_calls: CapabilitySource,
    pub supports_structured_output: CapabilitySource,
    pub supports_reasoning: CapabilitySource,
    pub supports_native_pdf: CapabilitySource,
    pub supports_prompt_caching: CapabilitySource,
    pub priced: CapabilitySource,
    pub specializations: CapabilitySource,
    pub context_window: Option<CapabilitySource>,
    pub max_output_tokens: Option<CapabilitySource>,
    pub max_images_per_request: Option<CapabilitySource>,
    pub max_images_and_documents_per_request: Option<CapabilitySource>,
    pub max_image_bytes: Option<CapabilitySource>,
    pub max_pdf_bytes: Option<CapabilitySource>,
    pub max_pdf_pages: Option<CapabilitySource>,
    pub max_request_media_bytes: Option<CapabilitySource>,
    pub max_message_text: Option<CapabilitySource>,
}

impl CapabilitySources {
    #[must_use]
    pub const fn uniform(base: CapabilitySource) -> Self {
        Self {
            input_modalities: base,
            output_modalities: base,
            request_kinds: base,
            supported_wire_formats: base,
            supports_tool_calls: base,
            supports_structured_output: base,
            supports_reasoning: base,
            supports_native_pdf: base,
            supports_prompt_caching: base,
            priced: base,
            specializations: base,
            context_window: None,
            max_output_tokens: None,
            max_images_per_request: None,
            max_images_and_documents_per_request: None,
            max_image_bytes: None,
            max_pdf_bytes: None,
            max_pdf_pages: None,
            max_request_media_bytes: None,
            max_message_text: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedCapabilities {
    pub wire_format: WireFormat,
    pub capabilities: ModelCapabilities,
    pub sources: CapabilitySources,
}
