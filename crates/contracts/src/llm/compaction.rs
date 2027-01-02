// SPDX-License-Identifier: AGPL-3.0-only

use serde::{Deserialize, Serialize};

pub const COMPACTION_SUMMARY_SCHEMA_NAME: &str = "compaction_summary";

pub const COMPACTION_SUMMARY_JSON_SCHEMA: &str = r#"{"type":"object","additionalProperties":false,"required":["goal","decisions","entities","done","open","tool_results"],"properties":{"goal":{"type":"string"},"decisions":{"type":"array","items":{"type":"string"}},"entities":{"type":"array","items":{"type":"string"}},"done":{"type":"array","items":{"type":"string"}},"open":{"type":"array","items":{"type":"string"}},"tool_results":{"type":"array","items":{"type":"string"}}}}"#;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompactionSummary {
    pub goal: String,
    pub decisions: Vec<String>,
    pub entities: Vec<String>,
    pub done: Vec<String>,
    pub open: Vec<String>,
    pub tool_results: Vec<String>,
}
