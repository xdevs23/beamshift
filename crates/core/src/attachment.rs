// SPDX-License-Identifier: AGPL-3.0-only

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StoredAttachment {
    pub storage_name: String,
    pub display_name: String,
    pub media_type: String,
    pub size_bytes: u64,
}
