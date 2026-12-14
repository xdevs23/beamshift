// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;

use crate::ledger::ConversationId;
use crate::manager_catalog::CatalogHarness;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagerSessionRecord {
    pub conversation_id: ConversationId,
    pub harness: CatalogHarness,
    pub harness_session_id: Option<String>,
    pub vm_id: Option<String>,
    pub updated_at: i64,
}

pub trait ManagerSessionStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    /// # Errors
    fn get_manager_session(
        &self,
        conversation_id: ConversationId,
    ) -> Result<Option<ManagerSessionRecord>, Self::Error>;

    /// # Errors
    fn upsert_manager_session(
        &self,
        conversation_id: ConversationId,
        harness: CatalogHarness,
        harness_session_id: Option<&str>,
        vm_id: Option<&str>,
    ) -> Result<ManagerSessionRecord, Self::Error>;

    /// # Errors
    fn set_manager_session_vm(
        &self,
        conversation_id: ConversationId,
        vm_id: &str,
    ) -> Result<(), Self::Error>;

    /// # Errors
    fn clear_manager_session_vm(&self, conversation_id: ConversationId) -> Result<(), Self::Error>;

    /// # Errors
    fn list_active_manager_sessions(&self) -> Result<Vec<ManagerSessionRecord>, Self::Error>;
}
