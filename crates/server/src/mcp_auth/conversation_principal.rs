// SPDX-License-Identifier: AGPL-3.0-only

use std::path::PathBuf;

use beamshift_core::ledger::{ConversationId, ConversationKind};
use beamshift_core::mcp_auth::{McpPrincipal, McpRole, McpSubject};
use beamshift_core::project::ProjectId;
use beamshift_guest_wire::McpBridgeConfig;

use crate::guest_credentials::{CredentialOwner, GuestService};

use super::{McpAccessPolicy, McpAuthError, McpTokenBroker};

impl McpTokenBroker {
    pub async fn provision_manager_conversation(
        &self,
        conv_id: ConversationId,
        project_id: &ProjectId,
        policy: Option<&McpAccessPolicy>,
    ) -> Result<PathBuf, McpAuthError> {
        self.provision_conversation_session(
            conv_id,
            project_id,
            McpSubject::ManagerConversation(conv_id),
            McpRole::ProjectManager,
            String::from("Project Manager"),
            policy,
        )
        .await
    }

    pub async fn provision_coding_conversation(
        &self,
        conv_id: ConversationId,
        project_id: &ProjectId,
        policy: Option<&McpAccessPolicy>,
    ) -> Result<PathBuf, McpAuthError> {
        self.provision_conversation_session(
            conv_id,
            project_id,
            McpSubject::CodingConversation(conv_id),
            McpRole::ManualSession,
            String::from("Session"),
            policy,
        )
        .await
    }

    pub async fn ensure_conversation_principal(
        &self,
        conv_id: ConversationId,
        kind: ConversationKind,
        project_id: &ProjectId,
        policy: Option<&McpAccessPolicy>,
    ) -> Result<Option<McpPrincipal>, McpAuthError> {
        let (expected_subject, expected_role) = match kind {
            ConversationKind::Manager => (
                McpSubject::ManagerConversation(conv_id),
                McpRole::ProjectManager,
            ),
            ConversationKind::Coding => (
                McpSubject::CodingConversation(conv_id),
                McpRole::ManualSession,
            ),
            ConversationKind::Scratch | ConversationKind::Subagent => return Ok(None),
        };

        if let Ok(Some(loaded)) = self
            .credentials
            .read_host_file(
                GuestService::Mcp,
                CredentialOwner::ManagerConversation(conv_id),
            )
            .await
            && let Ok(cfg) = serde_json::from_slice::<McpBridgeConfig>(&loaded.bytes)
            && let Ok(principal) = self.authenticate(&cfg.token)
            && principal.project_id == *project_id
            && principal.sub == expected_subject
            && principal.role == expected_role
        {
            return Ok(Some(principal));
        }

        let provisioned_path = match kind {
            ConversationKind::Manager => {
                self.provision_manager_conversation(conv_id, project_id, policy)
                    .await?
            }
            ConversationKind::Coding => {
                self.provision_coding_conversation(conv_id, project_id, policy)
                    .await?
            }
            ConversationKind::Scratch | ConversationKind::Subagent => return Ok(None),
        };
        tracing::debug!(
            conversation_id = conv_id.as_i64(),
            path = %provisioned_path.display(),
            "provisioned host MCP config for native conversation"
        );
        let Some(loaded) = self
            .credentials
            .read_host_file(
                GuestService::Mcp,
                CredentialOwner::ManagerConversation(conv_id),
            )
            .await
            .map_err(McpAuthError::Credentials)?
        else {
            return Err(McpAuthError::InvalidClaims);
        };
        let cfg: McpBridgeConfig = serde_json::from_slice(&loaded.bytes)
            .map_err(|source| McpAuthError::DecodeConfig { source })?;
        self.authenticate(&cfg.token).map(Some)
    }
}
