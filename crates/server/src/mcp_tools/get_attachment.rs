// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::OsStr;
use std::io::{self, Read};
use std::path::Path;
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use beamshift_confined_fs::ConfinedPathError;
use beamshift_contracts::{is_model_inline_image, is_safe_inline_image};
use beamshift_core::board::{BoardStore, TaskId};
use beamshift_core::board_comment::{CommentAttachmentId, CommentAttachmentRecord};
use beamshift_core::mcp_auth::{McpPermission, McpPrincipal};
use beamshift_store::SqliteStore;
use serde::Serialize;
use serde_json::Value;
use tokio::task;

use crate::attachment_media::sniff_file_media_type;
use crate::board_attachments::open_project_attachments_dir_under;

use super::types::{CallToolResult, GetAttachmentArgs, ToolContent};
use super::{ToolCallError, encode_json_result, parse_args, require_permission, run_store};

const MAX_MCP_IMAGE_RAW_BYTES: u64 = 11 * 1024 * 1024;
const MAX_MCP_TEXT_BYTES: usize = 256 * 1024;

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
    let project_id = principal.project_id.clone();
    let scoped_task_id = principal.scoped_task_id;
    let attachment_id = attachment_id.clone();
    let record = run_store(move || {
        let Some(record) = store.find_comment_attachment(&project_id, &attachment_id)? else {
            return Ok(None);
        };
        if let Some(scoped_id) = scoped_task_id
            && !task_visible_to_scope(&store, record.task_id, scoped_id)?
        {
            return Ok(None);
        }
        Ok(Some(record))
    })
    .await?;
    record.ok_or(ToolCallError::AttachmentNotFound)
}

fn task_visible_to_scope(
    store: &SqliteStore,
    attachment_task_id: TaskId,
    scoped_task_id: TaskId,
) -> Result<bool, beamshift_store::StoreError> {
    if attachment_task_id == scoped_task_id {
        return Ok(true);
    }
    if let Some(att_task) = store.get_task(attachment_task_id)?
        && att_task.parent_task_id == Some(scoped_task_id)
    {
        return Ok(true);
    }
    if let Some(scoped_task) = store.get_task(scoped_task_id)?
        && scoped_task.parent_task_id == Some(attachment_task_id)
    {
        return Ok(true);
    }
    Ok(false)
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
    let media_type =
        sniff_file_media_type(&mut file, storage_name).map_err(ReadAttachmentError::Io)?;

    if is_model_inline_image(media_type) {
        if size_bytes > MAX_MCP_IMAGE_RAW_BYTES {
            return Ok(LoadedAttachment::Metadata {
                media_type,
                size_bytes,
                reason: "oversized",
            });
        }
        let mut bytes = Vec::new();
        let cap = MAX_MCP_IMAGE_RAW_BYTES.saturating_add(1);
        let read_bytes = file
            .take(cap)
            .read_to_end(&mut bytes)
            .map_err(ReadAttachmentError::Io)?;
        let actual_len = u64::try_from(read_bytes).unwrap_or(u64::MAX);
        if actual_len > MAX_MCP_IMAGE_RAW_BYTES {
            return Ok(LoadedAttachment::Metadata {
                media_type,
                size_bytes: actual_len,
                reason: "oversized",
            });
        }
        let data = BASE64_STANDARD.encode(&bytes);
        return Ok(LoadedAttachment::Image {
            media_type,
            size_bytes: actual_len,
            data,
        });
    }

    if !media_type.eq_ignore_ascii_case("application/pdf") && !is_safe_inline_image(media_type) {
        let mut buf = Vec::new();
        let text_cap = u64::try_from(MAX_MCP_TEXT_BYTES.saturating_add(1)).unwrap_or(u64::MAX);
        let read_bytes = file
            .take(text_cap)
            .read_to_end(&mut buf)
            .map_err(ReadAttachmentError::Io)?;
        let truncated = read_bytes > MAX_MCP_TEXT_BYTES
            || size_bytes > u64::try_from(MAX_MCP_TEXT_BYTES).unwrap_or(u64::MAX);
        let slice = &buf[..buf.len().min(MAX_MCP_TEXT_BYTES)];
        if !slice.contains(&0)
            && let Some(content) = decode_bounded_utf8(slice, truncated)
        {
            return Ok(LoadedAttachment::Text {
                media_type,
                size_bytes,
                truncated,
                content,
            });
        }
    }

    Ok(LoadedAttachment::Metadata {
        media_type,
        size_bytes,
        reason: "binary_not_inlineable",
    })
}

fn decode_bounded_utf8(slice: &[u8], truncated: bool) -> Option<String> {
    match std::str::from_utf8(slice) {
        Ok(valid) => Some(valid.to_owned()),
        Err(err) if truncated && err.error_len().is_none() => {
            std::str::from_utf8(&slice[..err.valid_up_to()])
                .ok()
                .map(str::to_owned)
        }
        Err(_) => None,
    }
}
