// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use beamshift_core::llm::{Modality, ReasoningOrigin};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReasoningPartError {
    EmptyId,
    EmptyText,
    EmptySummary,
    EmptyEncrypted,
    EmptySignature,
    EmptyScheme,
    Vacuous,
}

impl fmt::Display for ReasoningPartError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyId => formatter.write_str("reasoning part id must not be empty"),
            Self::EmptyText => formatter.write_str("reasoning part text must not be empty"),
            Self::EmptySummary => formatter.write_str("reasoning part summary must not be empty"),
            Self::EmptyEncrypted => {
                formatter.write_str("reasoning part encrypted payload must not be empty")
            }
            Self::EmptySignature => {
                formatter.write_str("reasoning part signature must not be empty")
            }
            Self::EmptyScheme => formatter.write_str("reasoning part scheme must not be empty"),
            Self::Vacuous => formatter.write_str(
                "reasoning part must carry text, summary, encrypted payload, or signature",
            ),
        }
    }
}

impl Error for ReasoningPartError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReasoningPartInput {
    pub origin: ReasoningOrigin,
    pub id: Option<String>,
    pub text: Option<String>,
    pub summary: Option<String>,
    pub encrypted: Option<String>,
    pub signature: Option<String>,
    pub scheme: Option<String>,
    pub output_position: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReasoningPart {
    origin: ReasoningOrigin,
    id: Option<String>,
    text: Option<String>,
    summary: Option<String>,
    encrypted: Option<String>,
    signature: Option<String>,
    scheme: Option<String>,
    output_position: Option<u32>,
}

impl ReasoningPart {
    pub fn try_new(input: ReasoningPartInput) -> Result<Self, ReasoningPartError> {
        if input.id.as_deref().is_some_and(|s| s.trim().is_empty()) {
            return Err(ReasoningPartError::EmptyId);
        }
        if input.text.as_deref().is_some_and(str::is_empty) {
            return Err(ReasoningPartError::EmptyText);
        }
        if input.summary.as_deref().is_some_and(str::is_empty) {
            return Err(ReasoningPartError::EmptySummary);
        }
        if input
            .encrypted
            .as_deref()
            .is_some_and(|s| s.trim().is_empty())
        {
            return Err(ReasoningPartError::EmptyEncrypted);
        }
        if input
            .signature
            .as_deref()
            .is_some_and(|s| s.trim().is_empty())
        {
            return Err(ReasoningPartError::EmptySignature);
        }
        if input.scheme.as_deref().is_some_and(|s| s.trim().is_empty()) {
            return Err(ReasoningPartError::EmptyScheme);
        }
        if input.text.is_none()
            && input.summary.is_none()
            && input.encrypted.is_none()
            && input.signature.is_none()
        {
            return Err(ReasoningPartError::Vacuous);
        }
        Ok(Self {
            origin: input.origin,
            id: input.id,
            text: input.text,
            summary: input.summary,
            encrypted: input.encrypted,
            signature: input.signature,
            scheme: input.scheme,
            output_position: input.output_position,
        })
    }

    #[must_use]
    pub const fn origin(&self) -> &ReasoningOrigin {
        &self.origin
    }

    #[must_use]
    pub fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }

    #[must_use]
    pub fn text(&self) -> Option<&str> {
        self.text.as_deref()
    }

    #[must_use]
    pub fn summary(&self) -> Option<&str> {
        self.summary.as_deref()
    }

    #[must_use]
    pub fn encrypted(&self) -> Option<&str> {
        self.encrypted.as_deref()
    }

    #[must_use]
    pub fn signature(&self) -> Option<&str> {
        self.signature.as_deref()
    }

    #[must_use]
    pub fn scheme(&self) -> Option<&str> {
        self.scheme.as_deref()
    }

    #[must_use]
    pub const fn output_position(&self) -> Option<u32> {
        self.output_position
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaReference {
    pub storage_name: String,
    pub display_name: String,
    pub media_type: String,
    pub size_bytes: u64,
    pub modality: Modality,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineMedia {
    pub media_type: String,
    pub data: Vec<u8>,
    pub display_name: Option<String>,
    pub modality: Modality,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentPart {
    Text(String),
    ToolUse {
        call_id: String,
        name: String,
        input: String,
    },
    ToolResult {
        call_id: String,
        content: String,
        is_error: bool,
    },
    MediaReference(MediaReference),
    InlineMedia(InlineMedia),
    ReasoningPart(ReasoningPart),
}

#[must_use]
pub fn content_part_char_count(part: &ContentPart) -> u64 {
    let chars = match part {
        ContentPart::Text(text) => text.chars().count(),
        ContentPart::ToolUse {
            call_id,
            name,
            input,
        } => call_id.chars().count() + name.chars().count() + input.chars().count(),
        ContentPart::ToolResult {
            call_id, content, ..
        } => call_id.chars().count() + content.chars().count(),
        ContentPart::MediaReference(reference) => reference.display_name.chars().count(),
        ContentPart::InlineMedia(inline) => inline
            .display_name
            .as_deref()
            .map_or(0, |name| name.chars().count()),
        ContentPart::ReasoningPart(reasoning) => {
            reasoning.text().map_or(0, |s| s.chars().count())
                + reasoning.summary().map_or(0, |s| s.chars().count())
        }
    };
    u64::try_from(chars).unwrap_or(u64::MAX)
}
