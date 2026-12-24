// SPDX-License-Identifier: AGPL-3.0-only

use leptos::prelude::*;

use crate::api::{
    chat_attachment_delete_url, chat_attachment_preview_url, chat_attachments_upload_url,
    chat_conversation_attachments_base_url,
};
use crate::chat_role::{ChatScope, ChatSurfaceRole};
use crate::staged_attachments::{StagedAttachmentController, StagedAttachmentEndpoint};

const MANAGER_ATTACHMENT_ENDPOINT: StagedAttachmentEndpoint = StagedAttachmentEndpoint {
    upload: manager_upload_url,
    delete: manager_delete_url,
    preview: Some(manager_preview_url),
};

const SESSION_ATTACHMENT_ENDPOINT: StagedAttachmentEndpoint = StagedAttachmentEndpoint {
    upload: session_upload_url,
    delete: session_delete_url,
    preview: Some(session_preview_url),
};

const SCRATCH_ATTACHMENT_ENDPOINT: StagedAttachmentEndpoint = StagedAttachmentEndpoint {
    upload: scratch_upload_url,
    delete: scratch_delete_url,
    preview: Some(scratch_preview_url),
};

#[must_use]
pub fn manager_upload_url(project_id: Option<&str>) -> String {
    chat_attachments_upload_url(ChatSurfaceRole::Manager, project_id)
}

#[must_use]
pub fn manager_delete_url(project_id: Option<&str>, attachment_id: &str) -> String {
    chat_attachment_delete_url(ChatSurfaceRole::Manager, project_id, attachment_id)
}

#[must_use]
pub fn manager_preview_url(project_id: Option<&str>, attachment_id: &str) -> String {
    chat_attachment_preview_url(ChatSurfaceRole::Manager, project_id, attachment_id)
}

#[must_use]
pub fn session_upload_url(project_id: Option<&str>) -> String {
    chat_attachments_upload_url(ChatSurfaceRole::CodingSession, project_id)
}

#[must_use]
pub fn session_delete_url(project_id: Option<&str>, attachment_id: &str) -> String {
    chat_attachment_delete_url(ChatSurfaceRole::CodingSession, project_id, attachment_id)
}

#[must_use]
pub fn session_preview_url(project_id: Option<&str>, attachment_id: &str) -> String {
    chat_attachment_preview_url(ChatSurfaceRole::CodingSession, project_id, attachment_id)
}

#[must_use]
pub fn scratch_upload_url(project_id: Option<&str>) -> String {
    chat_attachments_upload_url(ChatSurfaceRole::ScratchSession, project_id)
}

#[must_use]
pub fn scratch_delete_url(project_id: Option<&str>, attachment_id: &str) -> String {
    chat_attachment_delete_url(ChatSurfaceRole::ScratchSession, project_id, attachment_id)
}

#[must_use]
pub fn scratch_preview_url(project_id: Option<&str>, attachment_id: &str) -> String {
    chat_attachment_preview_url(ChatSurfaceRole::ScratchSession, project_id, attachment_id)
}

#[must_use]
pub fn conversation_attachments_base_url(
    role: ChatSurfaceRole,
    project_id: Option<&str>,
    conversation_id: i64,
) -> String {
    chat_conversation_attachments_base_url(role, project_id, conversation_id)
}

pub fn new_chat_attachments(
    role: ChatSurfaceRole,
    scope: Memo<Option<ChatScope>>,
    show_toast: Callback<(String, bool)>,
) -> StagedAttachmentController {
    let endpoint = match role {
        ChatSurfaceRole::Manager => MANAGER_ATTACHMENT_ENDPOINT,
        ChatSurfaceRole::CodingSession => SESSION_ATTACHMENT_ENDPOINT,
        ChatSurfaceRole::ScratchSession => SCRATCH_ATTACHMENT_ENDPOINT,
    };
    StagedAttachmentController::new_persistent_chat(scope, endpoint, show_toast)
}
