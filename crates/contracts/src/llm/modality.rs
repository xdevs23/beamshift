// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModalityParseError {
    pub raw: String,
}

impl fmt::Display for ModalityParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown modality: {}", self.raw)
    }
}

impl Error for ModalityParseError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Modality {
    Text,
    Image,
    Document,
    Audio,
    Video,
    Vector,
}

impl Modality {
    pub const ALL: &'static [Self] = &[
        Self::Text,
        Self::Image,
        Self::Document,
        Self::Audio,
        Self::Video,
        Self::Vector,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Image => "image",
            Self::Document => "document",
            Self::Audio => "audio",
            Self::Video => "video",
            Self::Vector => "vector",
        }
    }
}

impl fmt::Display for Modality {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for Modality {
    type Err = ModalityParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "text" => Ok(Self::Text),
            "image" => Ok(Self::Image),
            "document" => Ok(Self::Document),
            "audio" => Ok(Self::Audio),
            "video" => Ok(Self::Video),
            "vector" => Ok(Self::Vector),
            other => Err(ModalityParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthEndpointCategoryParseError {
    pub raw: String,
}

impl fmt::Display for HealthEndpointCategoryParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown health endpoint category: {}", self.raw)
    }
}

impl Error for HealthEndpointCategoryParseError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthEndpointCategory {
    Chat,
    Decision,
    Embedding,
    Speech,
    Transcription,
    RealtimeVoice,
}

impl HealthEndpointCategory {
    pub const ALL: &'static [Self] = &[
        Self::Chat,
        Self::Decision,
        Self::Embedding,
        Self::Speech,
        Self::Transcription,
        Self::RealtimeVoice,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Decision => "decision",
            Self::Embedding => "embedding",
            Self::Speech => "speech",
            Self::Transcription => "transcription",
            Self::RealtimeVoice => "realtime_voice",
        }
    }
}

impl fmt::Display for HealthEndpointCategory {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for HealthEndpointCategory {
    type Err = HealthEndpointCategoryParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "chat" => Ok(Self::Chat),
            "decision" => Ok(Self::Decision),
            "embedding" => Ok(Self::Embedding),
            "speech" => Ok(Self::Speech),
            "transcription" => Ok(Self::Transcription),
            "realtime_voice" => Ok(Self::RealtimeVoice),
            other => Err(HealthEndpointCategoryParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestKindParseError {
    pub raw: String,
}

impl fmt::Display for RequestKindParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown request kind: {}", self.raw)
    }
}

impl Error for RequestKindParseError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestKind {
    Chat,
    Decision,
    Embedding,
    Speech,
    Transcription,
    VoiceCall,
}

impl RequestKind {
    pub const ALL: &'static [Self] = &[
        Self::Chat,
        Self::Decision,
        Self::Embedding,
        Self::Speech,
        Self::Transcription,
        Self::VoiceCall,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Decision => "decision",
            Self::Embedding => "embedding",
            Self::Speech => "speech",
            Self::Transcription => "transcription",
            Self::VoiceCall => "voice_call",
        }
    }

    #[must_use]
    pub const fn intrinsic_inputs(self) -> &'static [Modality] {
        match self {
            Self::Chat | Self::Decision | Self::Embedding | Self::Speech => &[Modality::Text],
            Self::Transcription | Self::VoiceCall => &[Modality::Audio],
        }
    }

    #[must_use]
    pub const fn output_modality(self) -> Modality {
        match self {
            Self::Chat | Self::Decision | Self::Transcription => Modality::Text,
            Self::Embedding => Modality::Vector,
            Self::Speech | Self::VoiceCall => Modality::Audio,
        }
    }

    #[must_use]
    pub const fn supports_effort(self) -> bool {
        matches!(self, Self::Chat | Self::Decision)
    }

    #[must_use]
    pub const fn health_category(self) -> HealthEndpointCategory {
        match self {
            Self::Chat => HealthEndpointCategory::Chat,
            Self::Decision => HealthEndpointCategory::Decision,
            Self::Embedding => HealthEndpointCategory::Embedding,
            Self::Speech => HealthEndpointCategory::Speech,
            Self::Transcription => HealthEndpointCategory::Transcription,
            Self::VoiceCall => HealthEndpointCategory::RealtimeVoice,
        }
    }
}

impl fmt::Display for RequestKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for RequestKind {
    type Err = RequestKindParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "chat" => Ok(Self::Chat),
            "decision" => Ok(Self::Decision),
            "embedding" => Ok(Self::Embedding),
            "speech" => Ok(Self::Speech),
            "transcription" => Ok(Self::Transcription),
            "voice_call" => Ok(Self::VoiceCall),
            other => Err(RequestKindParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireFormatParseError {
    pub raw: String,
}

impl fmt::Display for WireFormatParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown wire format: {}", self.raw)
    }
}

impl Error for WireFormatParseError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireFormat {
    ChatCompletions,
    Responses,
    Decisions,
}

impl WireFormat {
    pub const ALL: &'static [Self] = &[Self::ChatCompletions, Self::Responses, Self::Decisions];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ChatCompletions => "chat_completions",
            Self::Responses => "responses",
            Self::Decisions => "decisions",
        }
    }

    #[must_use]
    pub const fn supports_request_kind(self, kind: RequestKind) -> bool {
        match self {
            Self::ChatCompletions | Self::Responses => matches!(kind, RequestKind::Chat),
            Self::Decisions => matches!(kind, RequestKind::Decision),
        }
    }
}

impl fmt::Display for WireFormat {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for WireFormat {
    type Err = WireFormatParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "chat_completions" => Ok(Self::ChatCompletions),
            "responses" => Ok(Self::Responses),
            "decisions" => Ok(Self::Decisions),
            other => Err(WireFormatParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[must_use]
pub fn wire_format_for(
    request_kind: RequestKind,
    supported_formats: &[WireFormat],
    preferred: Option<WireFormat>,
) -> Option<WireFormat> {
    match request_kind {
        RequestKind::Decision => supported_formats
            .contains(&WireFormat::Decisions)
            .then_some(WireFormat::Decisions),
        RequestKind::Chat => {
            if let Some(pref) = preferred
                && matches!(pref, WireFormat::ChatCompletions | WireFormat::Responses)
                && supported_formats.contains(&pref)
            {
                return Some(pref);
            }
            if supported_formats.contains(&WireFormat::Responses) {
                Some(WireFormat::Responses)
            } else if supported_formats.contains(&WireFormat::ChatCompletions) {
                Some(WireFormat::ChatCompletions)
            } else {
                None
            }
        }
        RequestKind::Embedding
        | RequestKind::Speech
        | RequestKind::Transcription
        | RequestKind::VoiceCall => None,
    }
}
