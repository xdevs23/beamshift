// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::mcp_auth::{McpPrincipal, McpSubject};
use beamshift_skills::{
    SkillEntry, SkillRole, find_on_demand_skill_for_role, on_demand_skills_for_role,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::types::CallToolResult;
use super::{ToolCallError, encode_json_result, parse_args};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LoadSkillArgs {
    pub(super) skill_id: String,
}

#[derive(Serialize)]
struct LoadSkillOutput<'a> {
    id: &'a str,
    title: &'a str,
    description: &'a str,
    tier: &'a str,
    content: &'a str,
}

pub(super) fn skill_role_for_principal(principal: &McpPrincipal) -> Option<SkillRole> {
    match principal.sub {
        McpSubject::ManagerConversation(_) => Some(SkillRole::ProjectManager),
        McpSubject::CodingConversation(_) => Some(SkillRole::Coding),
        McpSubject::Subagent(_) | McpSubject::Vm(_) | McpSubject::Tab(_) => None,
    }
}

pub(super) fn can_load_skills(principal: &McpPrincipal) -> bool {
    skill_role_for_principal(principal)
        .is_some_and(|role| !on_demand_skills_for_role(role).is_empty())
}

pub(super) fn schema_skill_load(principal: &McpPrincipal) -> Value {
    let ids: Vec<&str> = skill_role_for_principal(principal)
        .map(on_demand_skills_for_role)
        .unwrap_or_default()
        .into_iter()
        .map(|skill| skill.id)
        .collect();
    json!({
        "type": "object",
        "required": ["skill_id"],
        "properties": {
            "skill_id": {
                "type": "string",
                "enum": ids,
                "description": "Identifier of the optional on-demand Beamshift skill to load."
            }
        },
        "additionalProperties": false
    })
}

pub(super) fn handle_skill_load(
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    let Some(role) = skill_role_for_principal(principal) else {
        return Err(ToolCallError::SkillLoadUnavailable);
    };
    if on_demand_skills_for_role(role).is_empty() {
        return Err(ToolCallError::SkillLoadUnavailable);
    }
    let args: LoadSkillArgs = parse_args(arguments)?;
    let skill = find_on_demand_skill_for_role(args.skill_id.trim(), role)
        .ok_or_else(|| ToolCallError::InvalidSkillId(args.skill_id))?;
    encode_json_result(&skill_output(skill))
}

fn skill_output(skill: &SkillEntry) -> LoadSkillOutput<'_> {
    LoadSkillOutput {
        id: skill.id,
        title: skill.title,
        description: skill.description,
        tier: skill.tier.as_str(),
        content: skill.body,
    }
}

#[cfg(test)]
mod tests {
    use beamshift_core::ledger::ConversationId;
    use beamshift_core::mcp_auth::{McpPrincipal, McpRole, McpSubject};
    use beamshift_core::project::ProjectId;
    use beamshift_core::subagent::SubagentId;
    use serde::Deserialize;
    use serde_json::json;

    use crate::mcp_tools::types::ToolContent;
    use crate::mcp_tools::{ToolCallError, list_tools};

    use super::{can_load_skills, handle_skill_load};

    #[derive(Deserialize)]
    struct DecodedSkill {
        id: String,
        tier: String,
        content: String,
    }

    #[test]
    fn skill_load_is_restricted_to_roles_with_on_demand_skills_and_rejects_auto_skills()
    -> Result<(), Box<dyn std::error::Error>> {
        let project = ProjectId::new("proj-skills");
        let manager = McpPrincipal::for_role(
            String::from("jti-manager"),
            McpSubject::ManagerConversation(ConversationId::new(1)),
            project.clone(),
            McpRole::ProjectManager,
            String::from("PM"),
        );
        let coding = McpPrincipal::for_role(
            String::from("jti-coding"),
            McpSubject::CodingConversation(ConversationId::new(2)),
            project.clone(),
            McpRole::ManualSession,
            String::from("Session"),
        );
        let subagent = McpPrincipal::for_role(
            String::from("jti-subagent"),
            McpSubject::Subagent(SubagentId::new(3)),
            project.clone(),
            McpRole::ManualSession,
            String::from("Subagent"),
        );
        let terminal = McpPrincipal::for_role(
            String::from("jti-vm"),
            McpSubject::Vm(String::from("vm-1")),
            project,
            McpRole::ManualSession,
            String::from("VM"),
        );

        assert!(can_load_skills(&manager));
        assert!(!can_load_skills(&coding));
        assert!(!can_load_skills(&subagent));
        assert!(!can_load_skills(&terminal));

        assert!(list_tools(&manager).iter().any(|t| t.name == "skill_load"));
        assert!(!list_tools(&coding).iter().any(|t| t.name == "skill_load"));
        assert!(!list_tools(&subagent).iter().any(|t| t.name == "skill_load"));
        assert!(!list_tools(&terminal).iter().any(|t| t.name == "skill_load"));

        let ok = handle_skill_load(&manager, Some(json!({ "skill_id": "visual-decisions" })))?;
        let Some(ToolContent::Text { text }) = ok.content.first() else {
            return Err("expected text payload from skill_load".into());
        };
        let decoded: DecodedSkill = serde_json::from_str(text)?;
        assert_eq!(decoded.id, "visual-decisions");
        assert_eq!(decoded.tier, "scoped");
        assert!(!decoded.content.is_empty());

        let auto_rejected =
            handle_skill_load(&manager, Some(json!({ "skill_id": "hollow-lattice" })));
        assert!(matches!(
            auto_rejected,
            Err(ToolCallError::InvalidSkillId(_))
        ));

        let auto_scoped_rejected =
            handle_skill_load(&manager, Some(json!({ "skill_id": "storing-data" })));
        assert!(matches!(
            auto_scoped_rejected,
            Err(ToolCallError::InvalidSkillId(_))
        ));

        let coding_denied =
            handle_skill_load(&coding, Some(json!({ "skill_id": "visual-decisions" })));
        assert!(matches!(
            coding_denied,
            Err(ToolCallError::SkillLoadUnavailable)
        ));

        let terminal_denied = handle_skill_load(&terminal, Some(json!({ "skill_id": "hygiene" })));
        assert!(matches!(
            terminal_denied,
            Err(ToolCallError::SkillLoadUnavailable)
        ));
        Ok(())
    }
}
