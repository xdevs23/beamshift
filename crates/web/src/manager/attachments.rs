// SPDX-License-Identifier: AGPL-3.0-only

use leptos::prelude::*;

use crate::api::encode_path_segment;
use crate::staged_attachments::{StagedAttachmentController, StagedAttachmentEndpoint};

const MANAGER_ATTACHMENT_ENDPOINT: StagedAttachmentEndpoint = StagedAttachmentEndpoint {
    upload_url: manager_upload_url,
    delete_url: manager_delete_url,
};

#[must_use]
pub fn manager_upload_url(project_id: &str) -> String {
    format!(
        "/api/projects/{}/manager/attachments",
        encode_path_segment(project_id)
    )
}

#[must_use]
pub fn manager_delete_url(project_id: &str, attachment_id: &str) -> String {
    format!(
        "/api/projects/{}/manager/attachments/{}",
        encode_path_segment(project_id),
        encode_path_segment(attachment_id)
    )
}

#[must_use]
pub fn manager_conversation_attachments_base_url(project_id: &str, conversation_id: i64) -> String {
    format!(
        "/api/projects/{}/manager/conversations/{conversation_id}/attachments",
        encode_path_segment(project_id)
    )
}

pub fn new_manager_attachments(
    project_id: Memo<String>,
    show_toast: Callback<(String, bool)>,
) -> StagedAttachmentController {
    StagedAttachmentController::new(project_id, MANAGER_ATTACHMENT_ENDPOINT, show_toast)
}
