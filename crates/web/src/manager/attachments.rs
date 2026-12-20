// SPDX-License-Identifier: AGPL-3.0-only

use leptos::prelude::*;

use crate::api::{
    chat_attachment_delete_url, chat_attachments_upload_url, chat_conversation_attachments_base_url,
};
use crate::chat_role::ChatSurfaceRole;
use crate::staged_attachments::{StagedAttachmentController, StagedAttachmentEndpoint};

const MANAGER_ATTACHMENT_ENDPOINT: StagedAttachmentEndpoint = StagedAttachmentEndpoint {
    upload_url: manager_upload_url,
    delete_url: manager_delete_url,
};

const SESSION_ATTACHMENT_ENDPOINT: StagedAttachmentEndpoint = StagedAttachmentEndpoint {
    upload_url: session_upload_url,
    delete_url: session_delete_url,
};

#[must_use]
pub fn manager_upload_url(project_id: &str) -> String {
    chat_attachments_upload_url(ChatSurfaceRole::Manager, project_id)
}

#[must_use]
pub fn manager_delete_url(project_id: &str, attachment_id: &str) -> String {
    chat_attachment_delete_url(ChatSurfaceRole::Manager, project_id, attachment_id)
}

#[must_use]
pub fn session_upload_url(project_id: &str) -> String {
    chat_attachments_upload_url(ChatSurfaceRole::CodingSession, project_id)
}

#[must_use]
pub fn session_delete_url(project_id: &str, attachment_id: &str) -> String {
    chat_attachment_delete_url(ChatSurfaceRole::CodingSession, project_id, attachment_id)
}

#[must_use]
pub fn conversation_attachments_base_url(
    role: ChatSurfaceRole,
    project_id: &str,
    conversation_id: i64,
) -> String {
    chat_conversation_attachments_base_url(role, project_id, conversation_id)
}

pub fn new_chat_attachments(
    role: ChatSurfaceRole,
    project_id: Memo<String>,
    show_toast: Callback<(String, bool)>,
) -> StagedAttachmentController {
    let endpoint = match role {
        ChatSurfaceRole::Manager => MANAGER_ATTACHMENT_ENDPOINT,
        ChatSurfaceRole::CodingSession => SESSION_ATTACHMENT_ENDPOINT,
    };
    StagedAttachmentController::new(project_id, endpoint, show_toast)
}
