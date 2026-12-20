// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::protocol::TurnIdentity;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum CodexTurnStatus {
    Completed,
    Interrupted,
    Failed,
    InProgress,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum CodexItemStatus {
    InProgress,
    Completed,
    Failed,
    Declined,
    Interrupted,
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TurnStartedNotification {
    pub(crate) thread_id: String,
    pub(crate) turn: TurnIdentity,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TurnCompletedNotification {
    pub(crate) thread_id: String,
    pub(crate) turn: CompletedTurnPayload,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CompletedTurnPayload {
    pub(crate) id: String,
    pub(crate) status: CodexTurnStatus,
    #[serde(default)]
    pub(crate) error: Option<CodexTurnError>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexTurnError {
    pub(crate) message: String,
    #[serde(default)]
    pub(crate) additional_details: Option<String>,
}

impl CodexTurnError {
    #[must_use]
    pub(crate) fn format_message(&self) -> String {
        let base = self.message.trim();
        match self
            .additional_details
            .as_deref()
            .map(str::trim)
            .filter(|detail| !detail.is_empty())
        {
            Some(detail) if !base.is_empty() && !base.contains(detail) => {
                format!("{base} ({detail})")
            }
            Some(detail) if base.is_empty() => detail.to_owned(),
            _ => base.to_owned(),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ErrorNotification {
    pub(crate) thread_id: String,
    pub(crate) error: CodexTurnError,
    #[serde(default)]
    pub(crate) will_retry: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentMessageDeltaNotification {
    pub(crate) thread_id: String,
    pub(crate) item_id: String,
    pub(crate) delta: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReasoningSummaryTextDeltaNotification {
    pub(crate) thread_id: String,
    pub(crate) item_id: String,
    pub(crate) summary_index: i64,
    pub(crate) delta: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReasoningTextDeltaNotification {
    pub(crate) thread_id: String,
    pub(crate) item_id: String,
    pub(crate) content_index: i64,
    pub(crate) delta: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ContextCompactedNotification {
    pub(crate) thread_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ItemNotification {
    pub(crate) thread_id: String,
    pub(crate) item: CodexThreadItem,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub(crate) enum CodexThreadItem {
    #[serde(rename_all = "camelCase")]
    AgentMessage {
        id: String,
        #[serde(default)]
        text: String,
    },
    #[serde(rename_all = "camelCase")]
    Reasoning {
        id: String,
        #[serde(default)]
        summary: Vec<String>,
        #[serde(default)]
        content: Vec<String>,
    },
    #[serde(rename_all = "camelCase")]
    CommandExecution {
        id: String,
        command: String,
        #[serde(default)]
        cwd: String,
        status: CodexItemStatus,
        #[serde(default)]
        aggregated_output: Option<String>,
        #[serde(default)]
        exit_code: Option<i32>,
    },
    #[serde(rename_all = "camelCase")]
    FileChange {
        id: String,
        #[serde(default)]
        changes: Vec<CodexFileChange>,
        status: CodexItemStatus,
    },
    #[serde(rename_all = "camelCase")]
    McpToolCall {
        id: String,
        server: String,
        tool: String,
        status: CodexItemStatus,
        #[serde(default)]
        arguments: Value,
        #[serde(default)]
        result: Option<CodexMcpToolResult>,
        #[serde(default)]
        error: Option<CodexMcpToolError>,
    },
    #[serde(rename_all = "camelCase")]
    WebSearch {
        id: String,
        query: String,
        #[serde(default)]
        action: Option<Value>,
        #[serde(default)]
        results: Option<Vec<Value>>,
    },
    #[serde(rename_all = "camelCase")]
    DynamicToolCall {
        id: String,
        tool: String,
        #[serde(default)]
        namespace: Option<String>,
        #[serde(default)]
        arguments: Value,
        status: CodexItemStatus,
        #[serde(default)]
        content_items: Option<Vec<CodexDynamicToolOutputItem>>,
        #[serde(default)]
        success: Option<bool>,
    },
    #[serde(rename_all = "camelCase")]
    ImageView { id: String, path: String },
    #[serde(rename_all = "camelCase")]
    CollabAgentToolCall {
        id: String,
        tool: String,
        status: CodexItemStatus,
        #[serde(default)]
        prompt: Option<String>,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        reasoning_effort: Option<String>,
        #[serde(default)]
        receiver_thread_ids: Vec<String>,
        #[serde(default)]
        agents_states: BTreeMap<String, CodexCollabAgentState>,
    },
    #[serde(rename_all = "camelCase")]
    ImageGeneration {
        id: String,
        status: CodexItemStatus,
        #[serde(default)]
        revised_prompt: Option<String>,
        #[serde(default)]
        result: String,
        #[serde(default)]
        saved_path: Option<String>,
        #[serde(default)]
        failure: Option<Value>,
    },
    #[serde(rename_all = "camelCase")]
    ContextCompaction { id: String },
    #[serde(rename_all = "camelCase")]
    EnteredReviewMode {
        id: String,
        #[serde(default)]
        review: String,
    },
    #[serde(rename_all = "camelCase")]
    ExitedReviewMode {
        id: String,
        #[serde(default)]
        review: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CodexFileChange {
    pub(crate) path: String,
    pub(crate) kind: Value,
    #[serde(default)]
    pub(crate) diff: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexMcpToolResult {
    #[serde(default)]
    pub(crate) content: Vec<Value>,
    #[serde(default)]
    pub(crate) structured_content: Option<Value>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct CodexMcpToolError {
    pub(crate) message: String,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub(crate) enum CodexDynamicToolOutputItem {
    InputText {
        text: String,
    },
    #[serde(rename_all = "camelCase")]
    InputImage {
        image_url: String,
    },
    #[serde(rename_all = "camelCase")]
    InputAudio {
        audio_url: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct CodexCollabAgentState {
    pub(crate) status: String,
    #[serde(default)]
    pub(crate) message: Option<String>,
}
