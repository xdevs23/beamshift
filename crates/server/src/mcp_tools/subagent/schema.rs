// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::ReasoningEffortLevel;
use beamshift_core::board::{TaskStatus, TaskTrack};
use beamshift_core::subagent::SubagentStatus;
use beamshift_skills::{SkillAction, SkillRole};
use serde_json::{Value, json};

use crate::mcp_tools::BoardTool;
use crate::mcp_tools::media::MAX_MCP_TEXT_BYTES;

const fn subagent_role_summary(role: SkillRole) -> &'static str {
    match role {
        SkillRole::Implementer => "scoped coding",
        SkillRole::LowLevelEngineering => {
            "gnarly low-level implementation details only (syscalls, wire/binary formats, FFI, concurrency, thorny algorithms) after parent defines architecture and interfaces; never for architecture; parent must reshape returned output into proper architecture before landing"
        }
        SkillRole::QuickMechanical => "small targeted edits",
        SkillRole::Security => "security audits, auth, crypto and safeguard-sensitive work",
        SkillRole::Designer => "UI/visual drafts",
        SkillRole::Copywriter => "product/marketing copy",
        SkillRole::Reviewer => "strict read-only audit/review",
        SkillRole::Scratch => "general research/analysis",
        SkillRole::Coding | SkillRole::ProjectManager => "general task",
    }
}

pub(in crate::mcp_tools) fn schema_subagent_list_models() -> Value {
    json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    })
}

pub(in crate::mcp_tools) fn schema_subagent_spawn() -> Value {
    let efforts: Vec<&str> = ReasoningEffortLevel::ALL
        .iter()
        .map(|effort| effort.as_str())
        .collect();
    let tracks: Vec<&str> = TaskTrack::ALL.iter().map(|track| track.as_str()).collect();
    let statuses: Vec<&str> = TaskStatus::ALL
        .iter()
        .map(|status| status.as_str())
        .collect();
    let skill_roles: Vec<&str> = SkillRole::SUBAGENT_ROLES
        .iter()
        .map(|role| role.as_str())
        .collect();
    let role_summaries = SkillRole::SUBAGENT_ROLES
        .iter()
        .map(|role| format!("{} ({})", role.as_str(), subagent_role_summary(*role)))
        .collect::<Vec<_>>()
        .join(", ");
    let role_list = skill_roles.join(", ");
    let reviewer_role = SkillRole::Reviewer.as_str();
    let list_models_tool = BoardTool::SubagentListModels.as_str();
    let actions: Vec<&str> = SkillAction::ALL
        .iter()
        .map(|action| action.as_str())
        .collect();
    json!({
        "type": "object",
        "required": ["role", "prompt"],
        "properties": {
            "role": {
                "type": "string",
                "description": format!("Short descriptive role for the subagent. Built-in predefined roles: {role_summaries}.")
            },
            "skill_role": {
                "type": "string",
                "enum": skill_roles,
                "description": format!("Optional explicit built-in guidance role ({role_list}) controlling injected Beamshift guidance, default model-role routing, and read-only enforcement for {reviewer_role}.")
            },
            "actions": {
                "type": "array",
                "items": { "type": "string", "enum": actions },
                "description": "Optional explicit action scopes to inject matching automatic Beamshift engineering guidance."
            },
            "prompt": {
                "type": "string",
                "description": "Complete task prompt for the subagent."
            },
            "model": {
                "type": "string",
                "description": format!("Optional canonical model slug from {list_models_tool}. When omitted, predefined roles automatically route through their configured Settings → Models → Role defaults preference chain (with strict unrecoverable-only fallback), falling back to the parent conversation model when unconfigured.")
            },
            "reasoning_effort": {
                "type": "string",
                "enum": efforts,
                "description": "Optional reasoning effort level."
            },
            "workspace_subdir": {
                "type": "string",
                "description": "Optional relative subdirectory inside the conversation workspace."
            },
            "allowed_permissions": {
                "type": "array",
                "items": { "type": "string" },
                "description": "Optional subset of parent MCP permissions to delegate (strict attenuation only)."
            },
            "allow_nested_subagents": {
                "type": "boolean",
                "description": "Whether this subagent may spawn nested child subagents (subject to maximum depth)."
            },
            "allowed_tracks": {
                "type": "array",
                "items": { "type": "string", "enum": tracks },
                "description": "Optional subset of parent board task tracks."
            },
            "allowed_target_statuses": {
                "type": "array",
                "items": { "type": "string", "enum": statuses },
                "description": "Optional subset of parent allowed target task statuses."
            },
            "allowed_subtask_target_statuses": {
                "type": "array",
                "items": { "type": "string", "enum": statuses },
                "description": "Optional subset of parent allowed subtask target statuses."
            },
            "scoped_task_id": {
                "type": "integer",
                "description": "Optional task ID to restrict board access to a single task and its subtree."
            }
        },
        "additionalProperties": false
    })
}

pub(in crate::mcp_tools) fn schema_subagent_send_message() -> Value {
    json!({
        "type": "object",
        "required": ["subagent_id", "message"],
        "properties": {
            "subagent_id": {
                "type": "integer",
                "description": "ID of the running subagent to steer."
            },
            "message": {
                "type": "string",
                "description": "Follow-up steering message for the running subagent."
            }
        },
        "additionalProperties": false
    })
}

pub(in crate::mcp_tools) fn schema_subagent_stop() -> Value {
    json!({
        "type": "object",
        "required": ["subagent_id"],
        "properties": {
            "subagent_id": {
                "type": "integer",
                "description": "ID of the running subagent to stop permanently."
            }
        },
        "additionalProperties": false
    })
}

pub(in crate::mcp_tools) fn schema_subagent_list() -> Value {
    let statuses: Vec<&str> = SubagentStatus::ALL
        .iter()
        .map(|status| status.as_str())
        .collect();
    json!({
        "type": "object",
        "properties": {
            "status": {
                "type": "string",
                "enum": statuses,
                "description": "Optional status filter."
            }
        },
        "additionalProperties": false
    })
}

pub(in crate::mcp_tools) fn schema_subagent_get_result() -> Value {
    json!({
        "type": "object",
        "required": ["subagent_id"],
        "properties": {
            "subagent_id": {
                "type": "integer",
                "description": "ID of the completed subagent."
            },
            "offset_bytes": {
                "type": "integer",
                "minimum": 0,
                "description": "UTF-8 byte offset into the submitted result content (default 0)."
            },
            "max_bytes": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_MCP_TEXT_BYTES,
                "description": "Maximum UTF-8 bytes to return per page."
            }
        },
        "additionalProperties": false
    })
}

pub(in crate::mcp_tools) fn schema_subagent_submit_result() -> Value {
    json!({
        "type": "object",
        "required": ["summary", "content"],
        "properties": {
            "summary": {
                "type": "string",
                "description": "Concise summary of the completed work delivered directly to the parent."
            },
            "content": {
                "type": "string",
                "description": "Complete deliverable output stored durably for the parent to read."
            }
        },
        "additionalProperties": false
    })
}
