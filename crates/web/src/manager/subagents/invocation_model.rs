// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    ManagerSubagentDetailResponse, ManagerSubagentInvocationDto, SubagentInvocationSourceWire,
    SubagentModelSourceWire,
};

use super::invocation_review_model::build_code_review_view_model;
use super::json_tokens::{count_raw_json_keys, pretty_print_json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GlanceTone {
    Neutral,
    Info,
    Review,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct InvocationGlanceChip {
    pub(super) tone: GlanceTone,
    pub(super) has_lock: bool,
    pub(super) label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum InvocationParamValue {
    Text(String),
    Prose(String),
    Chip(String),
    Chips(Vec<String>),
    Bool(bool),
    LockTrue,
    TaskLink(i64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct InvocationParamRow {
    pub(super) key: &'static str,
    pub(super) value: InvocationParamValue,
    pub(super) note: Option<String>,
}

impl InvocationParamRow {
    pub(super) fn plain(key: &'static str, value: InvocationParamValue) -> Self {
        Self {
            key,
            value,
            note: None,
        }
    }

    pub(super) fn with_note(
        key: &'static str,
        value: InvocationParamValue,
        note: impl Into<String>,
    ) -> Self {
        Self {
            key,
            value,
            note: Some(note.into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct InvocationViewModel {
    pub(super) subagent_id: i64,
    pub(super) source_tool_label: Option<&'static str>,
    pub(super) glance_chips: Vec<InvocationGlanceChip>,
    pub(super) params: Vec<InvocationParamRow>,
    pub(super) defaults: Vec<InvocationParamRow>,
    pub(super) prompt: Option<String>,
    pub(super) raw_json_pretty: Option<String>,
}

pub(super) fn model_source_note(source: SubagentModelSourceWire) -> Option<String> {
    match source {
        SubagentModelSourceWire::ExplicitOverride => Some(String::from("explicit override")),
        SubagentModelSourceWire::RoleDefault { role } => {
            Some(format!("via {} role default", role.display_name()))
        }
        SubagentModelSourceWire::InheritedFromParent => Some(String::from("inherited from parent")),
        SubagentModelSourceWire::CatalogDefault => Some(String::from("catalog default")),
        SubagentModelSourceWire::Unknown => None,
    }
}

fn format_count_label(count: usize, singular: &str, plural: &str) -> String {
    if count == 1 {
        format!("1 {singular}")
    } else {
        format!("{count} {plural}")
    }
}

fn build_spawn_glance_chips(inv: &ManagerSubagentInvocationDto) -> Vec<InvocationGlanceChip> {
    let mut glance_chips = Vec::new();
    if inv.read_only {
        glance_chips.push(InvocationGlanceChip {
            tone: GlanceTone::Info,
            has_lock: true,
            label: String::from("read_only"),
        });
    }
    if inv.skill_role_origin.is_explicit() {
        glance_chips.push(InvocationGlanceChip {
            tone: GlanceTone::Review,
            has_lock: false,
            label: inv.skill_role.clone(),
        });
    }
    if !inv.explicit_actions.is_empty() {
        glance_chips.push(InvocationGlanceChip {
            tone: GlanceTone::Neutral,
            has_lock: false,
            label: format_count_label(inv.explicit_actions.len(), "action", "actions"),
        });
    }
    if glance_chips.is_empty() {
        let key_count = count_raw_json_keys(&inv.raw_arguments_json);
        if key_count > 0 {
            glance_chips.push(InvocationGlanceChip {
                tone: GlanceTone::Neutral,
                has_lock: false,
                label: format_count_label(key_count, "explicit arg", "explicit args"),
            });
        }
    }
    glance_chips
}

fn append_spawn_attenuation_rows(
    inv: &ManagerSubagentInvocationDto,
    params: &mut Vec<InvocationParamRow>,
    defaults: &mut Vec<InvocationParamRow>,
) {
    if let Some(task_id) = inv.scoped_task_id {
        params.push(InvocationParamRow::plain(
            "scoped_task_id",
            InvocationParamValue::TaskLink(task_id),
        ));
    }
    if let Some(perms) = &inv.allowed_permissions {
        if inv.allowed_permissions_origin.is_explicit() {
            params.push(InvocationParamRow::plain(
                "allowed_permissions",
                InvocationParamValue::Chips(perms.clone()),
            ));
        } else {
            defaults.push(InvocationParamRow::with_note(
                "allowed_permissions",
                InvocationParamValue::Chips(perms.clone()),
                "enforced read-only",
            ));
        }
    }
    if inv.allow_nested_subagents_origin.is_explicit() {
        params.push(InvocationParamRow::plain(
            "allow_nested_subagents",
            InvocationParamValue::Bool(inv.allow_nested_subagents),
        ));
    } else {
        defaults.push(InvocationParamRow::plain(
            "allow_nested_subagents",
            InvocationParamValue::Bool(inv.allow_nested_subagents),
        ));
    }
    if let Some(tracks) = &inv.allowed_tracks {
        params.push(InvocationParamRow::plain(
            "allowed_tracks",
            InvocationParamValue::Chips(tracks.clone()),
        ));
    } else {
        defaults.push(InvocationParamRow::plain(
            "allowed_tracks",
            InvocationParamValue::Text(String::from("inherited")),
        ));
    }
    if let Some(statuses) = &inv.allowed_target_statuses {
        params.push(InvocationParamRow::plain(
            "allowed_target_statuses",
            InvocationParamValue::Chips(statuses.clone()),
        ));
    }
    if let Some(statuses) = &inv.allowed_subtask_target_statuses {
        params.push(InvocationParamRow::plain(
            "allowed_subtask_target_statuses",
            InvocationParamValue::Chips(statuses.clone()),
        ));
    }
    if inv.read_only {
        params.push(InvocationParamRow::with_note(
            "read_only",
            InvocationParamValue::LockTrue,
            format!("derived from skill_role: {}", inv.skill_role),
        ));
    } else {
        defaults.push(InvocationParamRow::with_note(
            "read_only",
            InvocationParamValue::Bool(false),
            format!("derived from skill_role: {}", inv.skill_role),
        ));
    }
}

fn build_spawn_view_model(
    detail: &ManagerSubagentDetailResponse,
    inv: &ManagerSubagentInvocationDto,
) -> InvocationViewModel {
    let glance_chips = build_spawn_glance_chips(inv);
    let mut params = vec![InvocationParamRow::plain(
        "role",
        InvocationParamValue::Text(detail.subagent.role.clone()),
    )];
    let mut defaults = Vec::new();

    if inv.skill_role_origin.is_explicit() {
        params.push(InvocationParamRow::plain(
            "skill_role",
            InvocationParamValue::Chip(inv.skill_role.clone()),
        ));
    } else {
        defaults.push(InvocationParamRow::with_note(
            "skill_role",
            InvocationParamValue::Text(inv.skill_role.clone()),
            "inferred from role",
        ));
    }

    let model_row = InvocationParamRow {
        key: "model",
        value: InvocationParamValue::Text(inv.resolved_model.clone()),
        note: model_source_note(inv.model_source),
    };
    if inv.requested_model.is_some() {
        params.push(model_row);
    } else {
        defaults.push(model_row);
    }

    if inv.reasoning_effort_origin.is_explicit() {
        params.push(InvocationParamRow::plain(
            "reasoning_effort",
            InvocationParamValue::Chip(inv.reasoning_effort.as_str().to_owned()),
        ));
    } else {
        let effort_note = match inv.model_source {
            SubagentModelSourceWire::RoleDefault { .. } => "role default",
            _ => "model default",
        };
        defaults.push(InvocationParamRow::with_note(
            "reasoning_effort",
            InvocationParamValue::Text(inv.reasoning_effort.as_str().to_owned()),
            effort_note,
        ));
    }

    if !inv.explicit_actions.is_empty() {
        params.push(InvocationParamRow::plain(
            "actions",
            InvocationParamValue::Chips(inv.explicit_actions.clone()),
        ));
    } else if !inv.actions.is_empty() {
        defaults.push(InvocationParamRow::with_note(
            "actions",
            InvocationParamValue::Chips(inv.actions.clone()),
            "inferred from role",
        ));
    }

    if inv.workspace_subdir_origin.is_explicit() {
        let display = if inv.workspace_subdir.is_empty() {
            String::from("\"\"")
        } else {
            inv.workspace_subdir.clone()
        };
        params.push(InvocationParamRow::plain(
            "workspace_subdir",
            InvocationParamValue::Text(display),
        ));
    } else {
        defaults.push(InvocationParamRow::with_note(
            "workspace_subdir",
            InvocationParamValue::Text(String::from("\"\"")),
            "workspace root",
        ));
    }

    append_spawn_attenuation_rows(inv, &mut params, &mut defaults);
    defaults.push(InvocationParamRow::plain(
        "harness",
        InvocationParamValue::Text(inv.harness.as_str().to_owned()),
    ));
    defaults.push(InvocationParamRow::plain(
        "depth",
        InvocationParamValue::Text(detail.subagent.depth.to_string()),
    ));

    InvocationViewModel {
        subagent_id: detail.subagent.id,
        source_tool_label: Some(inv.source_tool.as_str()),
        glance_chips,
        params,
        defaults,
        prompt: non_empty_trimmed(&detail.task_prompt),
        raw_json_pretty: Some(pretty_print_json(&inv.raw_arguments_json)),
    }
}

fn build_legacy_view_model(detail: &ManagerSubagentDetailResponse) -> InvocationViewModel {
    let sub = &detail.subagent;
    let mut params = vec![
        InvocationParamRow::plain("role", InvocationParamValue::Text(sub.role.clone())),
        InvocationParamRow::plain(
            "harness",
            InvocationParamValue::Text(sub.harness.as_str().to_owned()),
        ),
        InvocationParamRow::plain("model", InvocationParamValue::Text(sub.model.clone())),
        InvocationParamRow::plain(
            "reasoning_effort",
            InvocationParamValue::Chip(sub.reasoning_effort.as_str().to_owned()),
        ),
    ];
    let subdir = sub.workspace_subdir.trim();
    if !subdir.is_empty() {
        params.push(InvocationParamRow::plain(
            "workspace_subdir",
            InvocationParamValue::Text(subdir.to_owned()),
        ));
    }
    params.push(InvocationParamRow::plain(
        "depth",
        InvocationParamValue::Text(sub.depth.to_string()),
    ));

    InvocationViewModel {
        subagent_id: sub.id,
        source_tool_label: None,
        glance_chips: vec![InvocationGlanceChip {
            tone: GlanceTone::Neutral,
            has_lock: false,
            label: String::from("Recorded metadata"),
        }],
        params,
        defaults: Vec::new(),
        prompt: non_empty_trimmed(&detail.task_prompt),
        raw_json_pretty: None,
    }
}

pub(super) fn non_empty_trimmed(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[must_use]
pub(super) fn build_invocation_view_model(
    detail: &ManagerSubagentDetailResponse,
) -> InvocationViewModel {
    match detail.invocation.as_ref() {
        Some(inv) => match (inv.source_tool, inv.code_review.as_ref()) {
            (SubagentInvocationSourceWire::CodeReview, Some(cr)) => {
                build_code_review_view_model(detail, inv, cr)
            }
            _ => build_spawn_view_model(detail, inv),
        },
        None => build_legacy_view_model(detail),
    }
}
