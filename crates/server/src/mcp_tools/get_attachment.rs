// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::sync::Arc;

use beamshift_confined_fs::ConfinedPathError;
use beamshift_contracts::is_model_inline_image;
use beamshift_core::board::BoardStore;
use beamshift_core::board_comment::{CommentAttachmentId, CommentAttachmentRecord};
use beamshift_core::mcp_auth::{McpPermission, McpPrincipal};
use beamshift_store::SqliteStore;
use serde::Serialize;
use serde_json::Value;
use tokio::task;

use crate::attachment_media::sniff_attachment_header;
use crate::board_attachments::open_project_attachments_dir_under;

use super::media::{
    LoadedInlineImage, MAX_MCP_TEXT_BYTES, is_text_candidate_media_type, read_bounded_utf8_prefix,
    read_inline_image,
};
use super::scope::is_task_authorized_in_store;
use super::types::{CallToolResult, GetAttachmentArgs, ToolContent};
use super::{ToolCallError, encode_json_result, parse_args, require_permission, run_store};

#[derive(Serialize)]
struct AttachmentImageMetaOutput {
    id: String,
    filename: String,
    media_type: String,
    size_bytes: u64,
}

#[derive(Serialize)]
struct AttachmentTextOutput {
    id: String,
    filename: String,
    media_type: String,
    size_bytes: u64,
    truncated: bool,
    content: String,
}

#[derive(Serialize)]
struct AttachmentMetadataOutput {
    id: String,
    filename: String,
    media_type: String,
    size_bytes: u64,
    reason: &'static str,
}

enum LoadedAttachment {
    Image {
        media_type: &'static str,
        size_bytes: u64,
        data: String,
    },
    Text {
        media_type: &'static str,
        size_bytes: u64,
        truncated: bool,
        content: String,
    },
    Metadata {
        media_type: &'static str,
        size_bytes: u64,
        reason: &'static str,
    },
}

enum ReadAttachmentError {
    NotFound,
    Io(io::Error),
}

pub(super) async fn handle_get_attachment(
    store: &Arc<SqliteStore>,
    data_dir: &Path,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    require_permission(principal, McpPermission::BoardTasksRead)?;
    require_permission(principal, McpPermission::BoardCommentsRead)?;
    let args: GetAttachmentArgs = parse_args(arguments)?;
    let trimmed_id = args.attachment_id.trim();
    if trimmed_id.is_empty() {
        return Err(ToolCallError::AttachmentNotFound);
    }
    let attachment_id = CommentAttachmentId::new(trimmed_id);
    let record = resolve_authorized_attachment(store, principal, &attachment_id).await?;

    let dir_root = data_dir.to_path_buf();
    let project_id = principal.project_id.clone();
    let storage_name = record.attachment.storage_name.clone();
    let loaded = task::spawn_blocking(move || {
        read_attachment_payload(&dir_root, &project_id, &storage_name)
    })
    .await
    .map_err(ToolCallError::StorageJoin)?
    .map_err(|err| match err {
        ReadAttachmentError::NotFound => ToolCallError::AttachmentNotFound,
        ReadAttachmentError::Io(source) => ToolCallError::AttachmentIo(source),
    })?;

    let id = record.attachment_id.into_inner();
    let filename = record.attachment.display_name;
    match loaded {
        LoadedAttachment::Image {
            media_type,
            size_bytes,
            data,
        } => {
            let meta = serde_json::to_string(&AttachmentImageMetaOutput {
                id,
                filename,
                media_type: media_type.to_owned(),
                size_bytes,
            })
            .map_err(ToolCallError::SerializeOutput)?;
            Ok(CallToolResult {
                content: vec![
                    ToolContent::Text { text: meta },
                    ToolContent::Image {
                        data,
                        mime_type: media_type.to_owned(),
                    },
                ],
                is_error: None,
            })
        }
        LoadedAttachment::Text {
            media_type,
            size_bytes,
            truncated,
            content,
        } => encode_json_result(&AttachmentTextOutput {
            id,
            filename,
            media_type: media_type.to_owned(),
            size_bytes,
            truncated,
            content,
        }),
        LoadedAttachment::Metadata {
            media_type,
            size_bytes,
            reason,
        } => encode_json_result(&AttachmentMetadataOutput {
            id,
            filename,
            media_type: media_type.to_owned(),
            size_bytes,
            reason,
        }),
    }
}

async fn resolve_authorized_attachment(
    store: &Arc<SqliteStore>,
    principal: &McpPrincipal,
    attachment_id: &CommentAttachmentId,
) -> Result<CommentAttachmentRecord, ToolCallError> {
    let store = Arc::clone(store);
    let principal = principal.clone();
    let attachment_id = attachment_id.clone();
    let record = run_store(move || {
        let Some(record) = store.find_comment_attachment(&principal.project_id, &attachment_id)?
        else {
            return Ok(None);
        };
        if !is_task_authorized_in_store(&store, record.task_id, &principal)? {
            return Ok(None);
        }
        Ok(Some(record))
    })
    .await?;
    record.ok_or(ToolCallError::AttachmentNotFound)
}

fn read_attachment_payload(
    data_dir: &Path,
    project_id: &beamshift_core::project::ProjectId,
    storage_name: &str,
) -> Result<LoadedAttachment, ReadAttachmentError> {
    let dir =
        open_project_attachments_dir_under(data_dir, project_id).map_err(|err| match err {
            ConfinedPathError::NotFound
            | ConfinedPathError::OutsideRoot
            | ConfinedPathError::NotDirectory(_)
            | ConfinedPathError::NotRegular
            | ConfinedPathError::Symlink => ReadAttachmentError::NotFound,
            ConfinedPathError::PermissionDenied(io_err) | ConfinedPathError::Io(io_err) => {
                ReadAttachmentError::Io(io_err)
            }
        })?;
    let mut file = dir
        .open_regular_file_nofollow(OsStr::new(storage_name))
        .map_err(|err| {
            if err.kind() == io::ErrorKind::InvalidInput {
                ReadAttachmentError::NotFound
            } else {
                ReadAttachmentError::Io(err)
            }
        })?
        .ok_or(ReadAttachmentError::NotFound)?;

    let size_bytes = file.metadata().map_err(ReadAttachmentError::Io)?.len();
    let sniffed =
        sniff_attachment_header(&mut file, storage_name).map_err(ReadAttachmentError::Io)?;
    let media_type = sniffed.media_type;

    if is_model_inline_image(media_type) {
        return match read_inline_image(&mut file, size_bytes).map_err(ReadAttachmentError::Io)? {
            LoadedInlineImage::Inline { size_bytes, data } => Ok(LoadedAttachment::Image {
                media_type,
                size_bytes,
                data,
            }),
            LoadedInlineImage::Oversized { size_bytes } => Ok(LoadedAttachment::Metadata {
                media_type,
                size_bytes,
                reason: "oversized",
            }),
        };
    }

    if !sniffed.header_has_nul
        && is_text_candidate_media_type(media_type)
        && let Some((content, truncated)) = read_bounded_utf8_prefix(&mut file, MAX_MCP_TEXT_BYTES)
            .map_err(ReadAttachmentError::Io)?
    {
        return Ok(LoadedAttachment::Text {
            media_type,
            size_bytes,
            truncated,
            content,
        });
    }

    Ok(LoadedAttachment::Metadata {
        media_type,
        size_bytes,
        reason: "binary_not_inlineable",
    })
}
