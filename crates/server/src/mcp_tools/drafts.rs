// SPDX-License-Identifier: AGPL-3.0-only

use std::io;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

use beamshift_contracts::is_model_inline_image;
use beamshift_core::board::{BoardStore, MilestoneId, ProjectBoard, TaskId};
use beamshift_core::board_draft::{BoardDraft, DraftId, DraftKind, DraftStatus, DraftTarget};
use beamshift_core::mcp_auth::{McpPermission, McpPrincipal};
use beamshift_store::SqliteStore;
use serde::Serialize;
use serde_json::Value;
use tokio::task;

use crate::attachment_media::sniff_draft_header;
use crate::board_drafts_api::{OpenDraftFileError, open_draft_file};

use super::media::{
    LoadedInlineImage, MAX_MCP_TEXT_BYTES, ReadTextPageError, TextPageRead,
    is_text_candidate_media_type, read_inline_image, read_utf8_text_page,
};
use super::scope::{
    index_task_scopes, is_draft_authorized_in_snapshot, is_draft_authorized_in_store,
    is_milestone_authorized_in_snapshot, is_task_authorized_in_snapshot,
};
use super::types::{
    CallToolResult, DraftOutput, GetDraftArgs, ListDraftsArgs, ListDraftsOutput, ToolContent,
};
use super::{ToolCallError, encode_json_result, parse_args, require_permission, run_store};

#[derive(Serialize)]
struct DraftImageMetaOutput {
    #[serde(flatten)]
    draft: DraftOutput,
    media_type: String,
    size_bytes: u64,
}

#[derive(Serialize)]
struct DraftTextOutput {
    #[serde(flatten)]
    draft: DraftOutput,
    media_type: String,
    size_bytes: u64,
    offset_bytes: u64,
    truncated: bool,
    next_offset_bytes: Option<u64>,
    content: String,
}

#[derive(Serialize)]
struct DraftMetadataOutput {
    #[serde(flatten)]
    draft: DraftOutput,
    media_type: String,
    size_bytes: u64,
    reason: &'static str,
}

enum LoadedDraft {
    Image {
        media_type: &'static str,
        size_bytes: u64,
        data: String,
    },
    Text {
        media_type: &'static str,
        size_bytes: u64,
        offset_bytes: u64,
        truncated: bool,
        next_offset_bytes: Option<u64>,
        content: String,
    },
    Metadata {
        media_type: &'static str,
        size_bytes: u64,
        reason: &'static str,
    },
}

enum ReadDraftError {
    Open(OpenDraftFileError),
    TextPage(ReadTextPageError),
    Io(io::Error),
}

pub(super) async fn handle_list_drafts(
    store: &Arc<SqliteStore>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    require_permission(principal, McpPermission::BoardDraftsRead)?;
    let args: ListDraftsArgs = parse_args(arguments)?;
    if args.task_id.is_some() && args.milestone_id.is_some() {
        return Err(ToolCallError::ConflictingDraftTargetFilters);
    }
    if args.milestone_id.is_some() {
        require_permission(principal, McpPermission::BoardMilestonesRead)?;
    }
    let status_filter = args
        .status
        .as_deref()
        .map(DraftStatus::from_str)
        .transpose()
        .map_err(ToolCallError::InvalidDraftStatus)?;
    let kind_filter = args
        .kind
        .as_deref()
        .map(DraftKind::from_str)
        .transpose()
        .map_err(ToolCallError::InvalidDraftKind)?;
    let task_filter = args.task_id.map(TaskId::new);
    let milestone_filter = args.milestone_id.map(MilestoneId::new);

    let store = Arc::clone(store);
    let project_id = principal.project_id.clone();
    let board = run_store(move || store.load_board(&project_id)).await?;
    let tasks_by_id = index_task_scopes(&board.tasks, &principal.project_id);

    if let Some(wanted_task_id) = task_filter {
        let Some(task_scope) = tasks_by_id.get(&wanted_task_id).copied() else {
            return Err(ToolCallError::TaskNotFound);
        };
        if !is_task_authorized_in_snapshot(task_scope, principal, &tasks_by_id) {
            return Err(ToolCallError::TaskNotFound);
        }
    }
    if let Some(wanted_milestone_id) = milestone_filter {
        let exists = board
            .milestones
            .iter()
            .any(|milestone| milestone.id == wanted_milestone_id);
        if !exists
            || !is_milestone_authorized_in_snapshot(wanted_milestone_id, principal, &tasks_by_id)
        {
            return Err(ToolCallError::MilestoneNotFound);
        }
    }

    let drafts = board
        .drafts
        .iter()
        .filter(|draft| is_draft_authorized_in_snapshot(draft, principal, &tasks_by_id))
        .filter(|draft| task_filter.is_none_or(|wanted| draft.target == DraftTarget::Task(wanted)))
        .filter(|draft| {
            milestone_filter.is_none_or(|wanted| draft.target == DraftTarget::Milestone(wanted))
        })
        .filter(|draft| status_filter.is_none_or(|wanted| draft.status == wanted))
        .filter(|draft| kind_filter.is_none_or(|wanted| draft.kind == wanted))
        .map(DraftOutput::from)
        .collect();

    encode_json_result(&ListDraftsOutput { drafts })
}

pub(super) fn visible_task_drafts(
    board: &ProjectBoard,
    task_id: TaskId,
    principal: &McpPrincipal,
) -> Option<Vec<DraftOutput>> {
    if !principal.has_permission(McpPermission::BoardDraftsRead) {
        return None;
    }
    let tasks_by_id = index_task_scopes(&board.tasks, &principal.project_id);
    Some(
        board
            .drafts
            .iter()
            .filter(|draft| draft.target.task_id() == Some(task_id))
            .filter(|draft| is_draft_authorized_in_snapshot(draft, principal, &tasks_by_id))
            .map(DraftOutput::from)
            .collect(),
    )
}

pub(super) async fn handle_get_draft(
    store: &Arc<SqliteStore>,
    data_dir: &Path,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    require_permission(principal, McpPermission::BoardDraftsRead)?;
    let args: GetDraftArgs = parse_args(arguments)?;
    let offset_bytes = args.offset_bytes.unwrap_or(0);
    let max_bytes = match args.max_bytes {
        Some(requested) if (1..=MAX_MCP_TEXT_BYTES).contains(&requested) => requested,
        Some(_) => return Err(ToolCallError::InvalidDraftMaxBytes),
        None => MAX_MCP_TEXT_BYTES,
    };

    let draft_id = DraftId::new(args.draft_id);
    let draft = resolve_authorized_draft(store, principal, draft_id).await?;

    let store = Arc::clone(store);
    let data_dir = data_dir.to_path_buf();
    let draft_for_io = draft.clone();
    let loaded = task::spawn_blocking(move || {
        read_draft_payload(
            store.as_ref(),
            &data_dir,
            &draft_for_io,
            offset_bytes,
            max_bytes,
        )
    })
    .await
    .map_err(ToolCallError::StorageJoin)?
    .map_err(|err| match err {
        ReadDraftError::Open(open_err) => ToolCallError::OpenDraftFile(open_err),
        ReadDraftError::TextPage(ReadTextPageError::OffsetOutOfRange {
            offset_bytes,
            size_bytes,
        }) => ToolCallError::DraftOffsetOutOfRange {
            offset_bytes,
            size_bytes,
        },
        ReadDraftError::TextPage(ReadTextPageError::OffsetNotCharBoundary { offset_bytes }) => {
            ToolCallError::DraftOffsetNotCharBoundary { offset_bytes }
        }
        ReadDraftError::TextPage(ReadTextPageError::MaxBytesTooSmall {
            max_bytes,
            offset_bytes,
        }) => ToolCallError::DraftMaxBytesTooSmall {
            max_bytes,
            offset_bytes,
        },
        ReadDraftError::TextPage(ReadTextPageError::Io(io_err)) | ReadDraftError::Io(io_err) => {
            ToolCallError::DraftReadIo(io_err)
        }
    })?;

    let draft_output = DraftOutput::from(&draft);
    match loaded {
        LoadedDraft::Image {
            media_type,
            size_bytes,
            data,
        } => {
            let meta = serde_json::to_string(&DraftImageMetaOutput {
                draft: draft_output,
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
        LoadedDraft::Text {
            media_type,
            size_bytes,
            offset_bytes,
            truncated,
            next_offset_bytes,
            content,
        } => encode_json_result(&DraftTextOutput {
            draft: draft_output,
            media_type: media_type.to_owned(),
            size_bytes,
            offset_bytes,
            truncated,
            next_offset_bytes,
            content,
        }),
        LoadedDraft::Metadata {
            media_type,
            size_bytes,
            reason,
        } => encode_json_result(&DraftMetadataOutput {
            draft: draft_output,
            media_type: media_type.to_owned(),
            size_bytes,
            reason,
        }),
    }
}

async fn resolve_authorized_draft(
    store: &Arc<SqliteStore>,
    principal: &McpPrincipal,
    draft_id: DraftId,
) -> Result<BoardDraft, ToolCallError> {
    let store = Arc::clone(store);
    let principal = principal.clone();
    let authorized = run_store(move || {
        let Some(draft) = store.get_board_draft(draft_id)? else {
            return Ok(None);
        };
        let visible = is_draft_authorized_in_store(&store, &draft, &principal)?;
        Ok(visible.then_some(draft))
    })
    .await?;
    authorized.ok_or(ToolCallError::DraftNotFound)
}

fn read_draft_payload(
    store: &SqliteStore,
    data_dir: &Path,
    draft: &BoardDraft,
    offset_bytes: u64,
    max_bytes: usize,
) -> Result<LoadedDraft, ReadDraftError> {
    let mut opened = open_draft_file(store, data_dir, draft).map_err(ReadDraftError::Open)?;
    let size_bytes = opened.metadata.len();
    let file_name = opened
        .display_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let sniffed = sniff_draft_header(&mut opened.file, file_name).map_err(ReadDraftError::Io)?;
    let media_type = sniffed.media_type;

    if is_model_inline_image(media_type) {
        return match read_inline_image(&mut opened.file, size_bytes).map_err(ReadDraftError::Io)? {
            LoadedInlineImage::Inline { size_bytes, data } => Ok(LoadedDraft::Image {
                media_type,
                size_bytes,
                data,
            }),
            LoadedInlineImage::Oversized { size_bytes } => Ok(LoadedDraft::Metadata {
                media_type,
                size_bytes,
                reason: "oversized",
            }),
        };
    }

    if !sniffed.header_has_nul && is_text_candidate_media_type(media_type) {
        return match read_utf8_text_page(&mut opened.file, size_bytes, offset_bytes, max_bytes)
            .map_err(ReadDraftError::TextPage)?
        {
            TextPageRead::Text {
                content,
                truncated,
                next_offset_bytes,
            } => Ok(LoadedDraft::Text {
                media_type,
                size_bytes,
                offset_bytes,
                truncated,
                next_offset_bytes,
                content,
            }),
            TextPageRead::Binary => Ok(LoadedDraft::Metadata {
                media_type,
                size_bytes,
                reason: "binary_not_inlineable",
            }),
        };
    }

    Ok(LoadedDraft::Metadata {
        media_type,
        size_bytes,
        reason: "binary_not_inlineable",
    })
}
