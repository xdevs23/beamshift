// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SchemaVersion(u32);

impl SchemaVersion {
    #[must_use]
    pub const fn new(version: u32) -> Self {
        Self(version)
    }

    #[must_use]
    pub const fn as_u32(self) -> u32 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Migration {
    pub version: SchemaVersion,
    pub name: &'static str,
    pub sql: &'static str,
    pub disables_foreign_keys: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreStatus {
    pub schema_version: SchemaVersion,
    pub wal_enabled: bool,
    pub foreign_keys_enabled: bool,
}

pub trait Database: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    /// Returns the live status of the underlying store.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if querying the store state fails.
    fn status(&self) -> Result<StoreStatus, Self::Error>;
}
