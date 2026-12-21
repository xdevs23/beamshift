// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use crate::HarnessId;
use crate::ledger::{BlockId, ConversationId, NewBlock, StreamId};

macro_rules! string_id_newtype {
    ($name:ident) => {
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(String);

        impl $name {
            #[must_use]
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }

            #[must_use]
            pub fn into_inner(self) -> String {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(&self.0)
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                self.as_str()
            }
        }
    };
}

string_id_newtype!(HarnessSessionId);
string_id_newtype!(VmId);
string_id_newtype!(TurnId);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnReplayCursor {
    pub turn_id: TurnId,
    pub event_seq: u64,
    pub completed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagerSessionRecord {
    pub conversation_id: ConversationId,
    pub harness: HarnessId,
    pub harness_session_id: Option<HarnessSessionId>,
    pub vm_id: Option<VmId>,
    pub updated_at: i64,
}

pub trait ManagerSessionStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    fn get_manager_session(
        &self,
        conversation_id: ConversationId,
    ) -> Result<Option<ManagerSessionRecord>, Self::Error>;

    fn upsert_manager_session(
        &self,
        conversation_id: ConversationId,
        harness: &HarnessId,
        harness_session_id: Option<&HarnessSessionId>,
        vm_id: Option<&VmId>,
    ) -> Result<ManagerSessionRecord, Self::Error>;

    fn set_manager_session_vm(
        &self,
        conversation_id: ConversationId,
        vm_id: &VmId,
    ) -> Result<(), Self::Error>;

    fn clear_manager_session_vm(&self, conversation_id: ConversationId) -> Result<(), Self::Error>;

    fn list_active_manager_sessions(&self) -> Result<Vec<ManagerSessionRecord>, Self::Error>;

    fn get_manager_session_turn_cursor(
        &self,
        conversation_id: ConversationId,
    ) -> Result<Option<TurnReplayCursor>, Self::Error>;

    fn set_manager_session_turn_cursor(
        &self,
        conversation_id: ConversationId,
        turn_id: &TurnId,
        event_seq: u64,
        completed: bool,
    ) -> Result<(), Self::Error>;

    fn append_blocks_with_turn_cursor(
        &self,
        conversation_id: ConversationId,
        blocks: &[NewBlock],
        cursor: &TurnReplayCursor,
    ) -> Result<Vec<BlockId>, Self::Error>;

    fn finalize_streaming_block_with_turn_cursor(
        &self,
        conversation_id: ConversationId,
        stream_id: &StreamId,
        block: &NewBlock,
        cursor: &TurnReplayCursor,
    ) -> Result<BlockId, Self::Error>;
}
