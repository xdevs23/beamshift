// SPDX-License-Identifier: AGPL-3.0-only

use std::io;
use std::str::FromStr;
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use beamshift_core::mcp_auth::{McpPrincipal, McpRole, McpSubject};
use serde::Serialize;

use crate::draft_renderer::{
    DraftHtmlRenderer, DraftRenderError, DraftRenderLayout, DraftRenderRequest, DraftRenderTheme,
};

use super::ToolCallError;
use super::media::MAX_MCP_IMAGE_RAW_BYTES;
use super::types::{CallToolResult, DraftOutput, GetDraftArgs, ToolContent};

pub(super) struct ParsedRenderOptions {
    pub(super) layout: Option<DraftRenderLayout>,
    pub(super) theme: Option<DraftRenderTheme>,
    pub(super) state: Option<String>,
}

impl ParsedRenderOptions {
    pub(super) const fn is_requested(&self) -> bool {
        self.layout.is_some() || self.theme.is_some() || self.state.is_some()
    }
}

#[must_use]
pub(super) const fn can_read_raw_html_draft(principal: &McpPrincipal) -> bool {
    matches!(principal.role, McpRole::ProjectManager)
        && matches!(principal.sub, McpSubject::ManagerConversation(_))
        && principal.subagent_depth == 0
}

pub(super) fn parse_render_options(
    args: &GetDraftArgs,
) -> Result<ParsedRenderOptions, ToolCallError> {
    let layout = args
        .layout
        .as_deref()
        .map(DraftRenderLayout::from_str)
        .transpose()
        .map_err(ToolCallError::InvalidDraftLayout)?;
    let theme = args
        .theme
        .as_deref()
        .map(DraftRenderTheme::from_str)
        .transpose()
        .map_err(ToolCallError::InvalidDraftTheme)?;
    let state = match args.state.as_deref() {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(ToolCallError::DraftRender(DraftRenderError::BlankState));
            }
            Some(trimmed.to_owned())
        }
        None => None,
    };
    Ok(ParsedRenderOptions {
        layout,
        theme,
        state,
    })
}

#[derive(Serialize)]
struct DraftRenderEntryOutput {
    layout: &'static str,
    theme: &'static str,
    state: Option<String>,
    width: u32,
    height: u32,
    size_bytes: u64,
}

#[derive(Serialize)]
struct DraftRenderedMetaOutput {
    #[serde(flatten)]
    draft: DraftOutput,
    media_type: String,
    size_bytes: u64,
    rendered: bool,
    renders: Vec<DraftRenderEntryOutput>,
    available_layouts: &'static [&'static str],
    available_themes: &'static [&'static str],
    available_states: Vec<String>,
}

pub(super) async fn render_html_draft_result(
    draft_renderer: &Arc<dyn DraftHtmlRenderer>,
    draft_output: DraftOutput,
    size_bytes: u64,
    html_bytes: &[u8],
    requested_layout: Option<DraftRenderLayout>,
    requested_theme: Option<DraftRenderTheme>,
    requested_state: Option<&str>,
) -> Result<CallToolResult, ToolCallError> {
    let layouts = requested_layout.map_or_else(
        || vec![DraftRenderLayout::Desktop, DraftRenderLayout::Mobile],
        |layout| vec![layout],
    );
    let theme = requested_theme.unwrap_or_default();
    let batch = draft_renderer
        .render_html(DraftRenderRequest {
            html_bytes,
            layouts,
            theme,
            state: requested_state,
        })
        .await
        .map_err(ToolCallError::DraftRender)?;

    let mut render_entries = Vec::with_capacity(batch.renders.len());
    let mut content = Vec::with_capacity(batch.renders.len() + 1);
    let mut encoded_images = Vec::with_capacity(batch.renders.len());

    for image in batch.renders {
        let png_len = u64::try_from(image.png_bytes.len()).map_err(|_| {
            ToolCallError::DraftReadIo(io::Error::new(
                io::ErrorKind::InvalidData,
                "rendered PNG byte count exceeds u64",
            ))
        })?;
        if png_len > MAX_MCP_IMAGE_RAW_BYTES {
            return Err(ToolCallError::RenderedDraftImageOversized {
                layout: image.layout.as_str(),
                size_bytes: png_len,
            });
        }
        render_entries.push(DraftRenderEntryOutput {
            layout: image.layout.as_str(),
            theme: image.theme.as_str(),
            state: image.state,
            width: image.width,
            height: image.height,
            size_bytes: png_len,
        });
        encoded_images.push(ToolContent::Image {
            data: BASE64_STANDARD.encode(&image.png_bytes),
            mime_type: String::from("image/png"),
        });
    }

    let meta = serde_json::to_string(&DraftRenderedMetaOutput {
        draft: draft_output,
        media_type: String::from("text/html"),
        size_bytes,
        rendered: true,
        renders: render_entries,
        available_layouts: &DraftRenderLayout::ALL_NAMES,
        available_themes: &DraftRenderTheme::ALL_NAMES,
        available_states: batch.available_states,
    })
    .map_err(ToolCallError::SerializeOutput)?;

    content.push(ToolContent::Text { text: meta });
    content.extend(encoded_images);
    Ok(CallToolResult {
        content,
        is_error: None,
    })
}
