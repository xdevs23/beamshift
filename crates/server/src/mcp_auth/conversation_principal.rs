// SPDX-License-Identifier: AGPL-3.0-only

use std::path::PathBuf;
use std::sync::Arc;

use beamshift_core::ledger::{ConversationId, ConversationKind};
use beamshift_core::llm::SecretString;
use beamshift_core::mcp_auth::{McpPrincipal, McpRole, McpSubject};
use beamshift_core::project::ProjectId;
use beamshift_guest_wire::McpBridgeConfig;

use crate::guest_credentials::{CredentialOwner, GuestService};

use super::{
    LiveAccessBinding, McpAccessPolicy, McpAuthError, McpTokenBroker, apply_access_policy,
};

#[derive(Debug, Clone)]
pub struct ConversationMcpCredential {
    pub principal: McpPrincipal,
    pub bearer_token: SecretString,
}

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

    fn cached_principal_matches_policy(
        &self,
        principal: &McpPrincipal,
        cached_binding: LiveAccessBinding,
        expected_subject: &McpSubject,
        expected_role: McpRole,
        project_id: &ProjectId,
        policy: Option<&McpAccessPolicy>,
    ) -> bool {
        if principal.project_id != *project_id
            || principal.sub != *expected_subject
            || principal.role != expected_role
            || principal.scoped_task_id.is_some()
            || principal.subagent_depth != 0
        {
            return false;
        }
        let mut expected = McpPrincipal::for_role(
            String::new(),
            expected_subject.clone(),
            project_id.clone(),
            expected_role,
            String::new(),
        );
        let mut notify_enabled = false;
        let expected_binding = apply_access_policy(
            &mut expected,
            &mut notify_enabled,
            policy,
            self.store.is_some(),
        );
        cached_binding == expected_binding
            && principal.role_id == expected.role_id
            && principal.link_id == expected.link_id
            && principal.permissions == expected.permissions
    }

    pub async fn ensure_conversation_principal(
        self: &Arc<Self>,
        conv_id: ConversationId,
        kind: ConversationKind,
        project_id: &ProjectId,
        policy: Option<&McpAccessPolicy>,
    ) -> Result<Option<ConversationMcpCredential>, McpAuthError> {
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
            && let Ok((_, cached_binding)) = self.authenticate_registered(&cfg.token)
            && let Ok(live_principal) = self.authenticate_live(&cfg.token).await
            && self.cached_principal_matches_policy(
                &live_principal,
                cached_binding,
                &expected_subject,
                expected_role,
                project_id,
                policy,
            )
        {
            return Ok(Some(ConversationMcpCredential {
                principal: live_principal,
                bearer_token: SecretString::new(cfg.token),
            }));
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
        let principal = self.authenticate_live(&cfg.token).await?;
        Ok(Some(ConversationMcpCredential {
            principal,
            bearer_token: SecretString::new(cfg.token),
        }))
    }
}
