// SPDX-License-Identifier: AGPL-3.0-only

use serde::{Deserialize, Serialize};

use crate::{PutServerDraftResponse, ServerDraftConflictResponse};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ChatSubscriptionScope {
    Manager { project_id: String },
    Coding { project_id: String },
    Scratch,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum WsSaveDraftOutcome {
    Saved(PutServerDraftResponse),
    Conflict(ServerDraftConflictResponse),
    Error {
        status: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        message: String,
    },
}

#[cfg(test)]
mod tests {
    use serde::Serialize;
    use serde::de::DeserializeOwned;

    use super::{ChatSubscriptionScope, WsSaveDraftOutcome};
    use crate::{
        ClientMessage, ComponentVersions, DraftScopeKindWire, GetServerDraftResponse,
        ManagerBlockDto, ManagerBlockPayloadDto, ManagerBlocksTailResponse, ManagerRole,
        ManagerTailDeltaDto, PROTOCOL_VERSION, PutServerDraftRequest, PutServerDraftResponse,
        ServerDraftConflictResponse, ServerDraftDto, ServerDraftQuoteDto, ServerMessage,
    };

    fn round_trip<T: Serialize + DeserializeOwned>(value: &T) -> Result<T, serde_json::Error> {
        serde_json::from_str(&serde_json::to_string(value)?)
    }

    fn sample_draft() -> ServerDraftDto {
        ServerDraftDto {
            project_id: Some(String::from("proj-1")),
            scope_kind: DraftScopeKindWire::ManagerChat,
            target_id: String::from("7"),
            body: String::from("draft body"),
            title: None,
            attachment_ids: vec![String::from("att-1")],
            attachments: Vec::new(),
            quotes: vec![ServerDraftQuoteDto {
                quote_id: String::from("q0"),
                label: String::from("Quote"),
                text: String::from("quoted"),
            }],
            revision: 3,
            updated_at: 100,
            updated_by_link_id: Some(9),
        }
    }

    fn sample_tail() -> ManagerBlocksTailResponse {
        ManagerBlocksTailResponse {
            conversation_id: 7,
            delta: ManagerTailDeltaDto {
                reset_required: false,
                blocks: vec![ManagerBlockDto {
                    id: 12,
                    created_at: 50,
                    payload: ManagerBlockPayloadDto::Text {
                        role: ManagerRole::Assistant,
                        content: String::from("hello"),
                        queued_from: None,
                    },
                }],
                updated_blocks: Vec::new(),
                removed_block_ids: vec![11],
                newest_loaded_block_id: Some(12),
            },
            conversations: Vec::new(),
            active_conversation: None,
            streaming_tails: Vec::new(),
            queued_messages: Vec::new(),
            queued_parked_by_stop: false,
            settings: None,
            latest_project_settings: None,
            is_running: true,
            has_background_work: false,
            background_tasks: Vec::new(),
            run_status: None,
            subagents: Vec::new(),
            recovery: None,
            owning_vm: None,
            available_commands: Vec::new(),
            ..ManagerBlocksTailResponse::default()
        }
    }

    #[test]
    fn realtime_client_messages_round_trip() -> Result<(), serde_json::Error> {
        let project_id = Some(String::from("proj-1"));
        let messages = [
            ClientMessage::SubscribeConversation {
                sub_id: 1,
                scope: ChatSubscriptionScope::Manager {
                    project_id: String::from("proj-1"),
                },
                conversation_id: 7,
                after_block_id: 11,
            },
            ClientMessage::SubscribeConversation {
                sub_id: 2,
                scope: ChatSubscriptionScope::Coding {
                    project_id: String::from("proj-1"),
                },
                conversation_id: 8,
                after_block_id: 0,
            },
            ClientMessage::SubscribeConversation {
                sub_id: 3,
                scope: ChatSubscriptionScope::Scratch,
                conversation_id: 9,
                after_block_id: 4,
            },
            ClientMessage::UnsubscribeConversation { sub_id: 1 },
            ClientMessage::SubscribeDraft {
                sub_id: 4,
                project_id: project_id.clone(),
                scope_kind: DraftScopeKindWire::BoardTask,
                target_id: String::from("task:3:title"),
            },
            ClientMessage::UnsubscribeDraft { sub_id: 4 },
            ClientMessage::SaveDraft {
                req_id: 5,
                project_id: project_id.clone(),
                request: PutServerDraftRequest {
                    scope_kind: DraftScopeKindWire::ManagerChat,
                    target_id: String::from("7"),
                    body: String::from("draft body"),
                    title: Some(String::from("title")),
                    attachment_ids: vec![String::from("att-1")],
                    quotes: sample_draft().quotes,
                    expected_revision: Some(2),
                },
            },
            ClientMessage::DeleteDraft {
                req_id: 6,
                project_id: None,
                scope_kind: DraftScopeKindWire::ScratchChat,
                target_id: String::from("new"),
                expected_revision: None,
            },
        ];
        for message in messages {
            assert_eq!(round_trip(&message)?, message);
        }
        Ok(())
    }

    #[test]
    fn realtime_server_messages_round_trip() -> Result<(), serde_json::Error> {
        let messages = [
            ServerMessage::ConversationTail {
                sub_id: 1,
                tail: Box::new(sample_tail()),
            },
            ServerMessage::DraftSnapshot {
                sub_id: 2,
                response: GetServerDraftResponse {
                    draft: Some(sample_draft()),
                    revision: Some(3),
                },
            },
            ServerMessage::DraftSnapshot {
                sub_id: 2,
                response: GetServerDraftResponse {
                    draft: None,
                    revision: Some(4),
                },
            },
            ServerMessage::DraftSaved {
                req_id: 3,
                outcome: WsSaveDraftOutcome::Saved(PutServerDraftResponse {
                    draft: Some(sample_draft()),
                    revision: Some(3),
                }),
            },
            ServerMessage::DraftSaved {
                req_id: 4,
                outcome: WsSaveDraftOutcome::Conflict(ServerDraftConflictResponse {
                    code: String::from("draft_revision_conflict"),
                    message: String::from("stale"),
                    draft: Some(sample_draft()),
                    revision: Some(3),
                }),
            },
            ServerMessage::DraftSaved {
                req_id: 5,
                outcome: WsSaveDraftOutcome::Error {
                    status: 404,
                    code: Some(String::from("not_found")),
                    message: String::from("Resource not found."),
                },
            },
            ServerMessage::DraftDeleted {
                req_id: 6,
                ok: true,
                status: None,
                code: None,
                message: None,
            },
            ServerMessage::DraftDeleted {
                req_id: 7,
                ok: false,
                status: Some(409),
                code: Some(String::from("draft_revision_conflict")),
                message: Some(String::from("stale")),
            },
        ];
        for message in messages {
            assert_eq!(round_trip(&message)?, message);
        }
        Ok(())
    }

    #[test]
    fn hello_without_realtime_sync_reads_as_unsupported() -> Result<(), serde_json::Error> {
        let legacy: ServerMessage = serde_json::from_str(
            r#"{"type":"hello","server_version":"0.1.0","protocol_version":2,"schema_version":1}"#,
        )?;
        assert!(matches!(
            legacy,
            ServerMessage::Hello {
                realtime_sync: false,
                ..
            }
        ));

        let current = ServerMessage::Hello {
            server_version: String::from("0.1.0"),
            protocol_version: PROTOCOL_VERSION,
            schema_version: 1,
            boot_id: None,
            web_assets_hash: None,
            components: ComponentVersions::new(),
            realtime_sync: true,
        };
        assert_eq!(round_trip(&current)?, current);
        Ok(())
    }
}
