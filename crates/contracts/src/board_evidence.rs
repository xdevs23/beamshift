// SPDX-License-Identifier: AGPL-3.0-only

use std::ops::Not;

use serde::{Deserialize, Serialize};

use crate::AuthorKindWire;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskEvidenceKindWire {
    Command,
    File,
    Link,
    Note,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskEvidenceRecord {
    pub id: i64,
    pub task_id: i64,
    pub kind: TaskEvidenceKindWire,
    pub title: String,
    pub summary: String,
    pub reference: String,
    pub author_kind: AuthorKindWire,
    pub author_label: String,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default, skip_serializing_if = "Not::not")]
    pub has_content: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Not::not")]
    pub is_image: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}
