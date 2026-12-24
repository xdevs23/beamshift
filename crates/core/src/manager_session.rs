// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::str::FromStr;

use crate::HarnessId;
use crate::ledger::{BlockId, ConversationId, NewBlock, StreamId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmIdError {
    Empty,
    TooLong,
    LeadingDash,
    InvalidCharacter,
}

impl fmt::Display for VmIdError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => formatter.write_str("VM identifier must not be empty"),
            Self::TooLong => write!(
                formatter,
                "VM identifier must be at most {} characters",
                VmId::MAX_LEN
            ),
            Self::LeadingDash => formatter.write_str("VM identifier must not start with '-'"),
            Self::InvalidCharacter => formatter.write_str(
                "VM identifier must contain only ASCII letters, digits, dashes, or underscores",
            ),
        }
    }
}

impl Error for VmIdError {}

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
string_id_newtype!(TurnId);

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VmId(String);

impl VmId {
    pub const MAX_LEN: usize = 64;

    pub fn parse(raw: &str) -> Result<Self, VmIdError> {
        Self::validate(raw)?;
        Ok(Self(raw.to_owned()))
    }

    pub fn validate(raw: &str) -> Result<(), VmIdError> {
        let bytes = raw.as_bytes();
        if bytes.is_empty() {
            return Err(VmIdError::Empty);
        }
        if bytes.len() > Self::MAX_LEN {
            return Err(VmIdError::TooLong);
        }
        if bytes[0] == b'-' {
            return Err(VmIdError::LeadingDash);
        }
        if !bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-' || *byte == b'_')
        {
            return Err(VmIdError::InvalidCharacter);
        }
        Ok(())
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

impl fmt::Display for VmId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl AsRef<str> for VmId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl FromStr for VmId {
    type Err = VmIdError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw)
    }
}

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

    fn delete_manager_session(&self, conversation_id: ConversationId) -> Result<(), Self::Error>;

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

#[cfg(test)]
mod tests {
    use super::{VmId, VmIdError};

    #[test]
    fn vm_id_parse_accepts_valid_identifiers() -> Result<(), VmIdError> {
        let max_len = "a".repeat(VmId::MAX_LEN);
        for candidate in ["a", "0", "_vm", "vm-1_AZ", max_len.as_str()] {
            let parsed = VmId::parse(candidate)?;
            assert_eq!(parsed.as_str(), candidate);
            assert_eq!(candidate.parse::<VmId>(), Ok(parsed));
            assert_eq!(VmId::validate(candidate), Ok(()));
        }
        Ok(())
    }

    #[test]
    fn vm_id_parse_rejects_empty_too_long_leading_dash_and_invalid_chars() {
        assert_eq!(VmId::parse(""), Err(VmIdError::Empty));
        assert_eq!(
            VmId::parse(&"a".repeat(VmId::MAX_LEN + 1)),
            Err(VmIdError::TooLong)
        );
        for leading_dash in ["-", "-a", "--all", "-flag_1"] {
            assert_eq!(VmId::parse(leading_dash), Err(VmIdError::LeadingDash));
            assert_eq!(VmId::validate(leading_dash), Err(VmIdError::LeadingDash));
        }
        for invalid in [
            " vm-1", "vm-1 ", "vm 1", "vm\t1", "vm-1\n", "vm-1\r", "vm-\0-1", "vm-1\x1b", "vm-ü",
            "vm-🚀", "vm/1", "vm..1",
        ] {
            assert_eq!(VmId::parse(invalid), Err(VmIdError::InvalidCharacter));
            assert_eq!(VmId::validate(invalid), Err(VmIdError::InvalidCharacter));
        }
    }
}
