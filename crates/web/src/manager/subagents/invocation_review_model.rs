// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    CodeReviewTaskSourceWire, ManagerSubagentCodeReviewInvocationDto,
    ManagerSubagentDetailResponse, ManagerSubagentInvocationDto,
};

use super::invocation_model::{
    GlanceTone, InvocationGlanceChip, InvocationParamRow, InvocationParamValue,
    InvocationViewModel, append_reasoning_effort_row, model_row_note, non_empty_trimmed,
};
use super::json_tokens::pretty_print_json;

fn append_code_review_scope_rows(
    inv: &ManagerSubagentInvocationDto,
    cr: &ManagerSubagentCodeReviewInvocationDto,
    params: &mut Vec<InvocationParamRow>,
    defaults: &mut Vec<InvocationParamRow>,
) {
    if inv.workspace_subdir_origin.is_explicit() || !inv.workspace_subdir.is_empty() {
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
    if let Some(base_ref) = &cr.base_ref {
        params.push(InvocationParamRow::plain(
            "base_ref",
            InvocationParamValue::Text(base_ref.clone()),
        ));
    }
    if let Some(task_id) = cr.task_id {
        match cr.task_id_source {
            Some(CodeReviewTaskSourceWire::Explicit) => {
                params.push(InvocationParamRow::plain(
                    "task_id",
                    InvocationParamValue::TaskLink(task_id),
                ));
            }
            Some(CodeReviewTaskSourceWire::ActiveClaim) => {
                defaults.push(InvocationParamRow::with_note(
                    "task_id",
                    InvocationParamValue::TaskLink(task_id),
                    "from active claim",
                ));
            }
            Some(CodeReviewTaskSourceWire::ParentScopedTask) => {
                defaults.push(InvocationParamRow::with_note(
                    "task_id",
                    InvocationParamValue::TaskLink(task_id),
                    "from parent scoped task",
                ));
            }
            Some(CodeReviewTaskSourceWire::Unknown) | None => {
                defaults.push(InvocationParamRow::plain(
                    "task_id",
                    InvocationParamValue::TaskLink(task_id),
                ));
            }
        }
    }
    if let Some(lenses) = &cr.requested_lenses {
        params.push(InvocationParamRow::plain(
            "lenses",
            InvocationParamValue::Chips(lenses.clone()),
        ));
    }
    if let Some(author_model) = &cr.author_model {
        if cr.author_model_origin.is_explicit() {
            params.push(InvocationParamRow::plain(
                "author_model",
                InvocationParamValue::Text(author_model.clone()),
            ));
        } else {
            defaults.push(InvocationParamRow::with_note(
                "author_model",
                InvocationParamValue::Text(author_model.clone()),
                "from parent conversation",
            ));
        }
    }
    if let Some(focus) = &cr.focus {
        params.push(InvocationParamRow::plain(
            "focus",
            InvocationParamValue::Prose(focus.clone()),
        ));
    }
    if cr.has_author_summary {
        params.push(InvocationParamRow::with_note(
            "author_summary",
            InvocationParamValue::Text(String::from("provided")),
            "in raw JSON",
        ));
    }
    if cr.has_previous_findings {
        params.push(InvocationParamRow::with_note(
            "previous_findings",
            InvocationParamValue::Text(String::from("provided")),
            "re-review",
        ));
    }
}

pub(super) fn build_code_review_view_model(
    detail: &ManagerSubagentDetailResponse,
    inv: &ManagerSubagentInvocationDto,
    cr: &ManagerSubagentCodeReviewInvocationDto,
) -> InvocationViewModel {
    let mut glance_chips = Vec::new();
    if inv.read_only {
        glance_chips.push(InvocationGlanceChip {
            tone: GlanceTone::Info,
            has_lock: true,
            label: String::from("read_only"),
        });
    }
    glance_chips.push(InvocationGlanceChip {
        tone: GlanceTone::Neutral,
        has_lock: false,
        label: cr.lens_id.clone(),
    });

    let mut params = vec![
        InvocationParamRow::plain("lens_id", InvocationParamValue::Chip(cr.lens_id.clone())),
        InvocationParamRow::plain(
            "skill_role",
            InvocationParamValue::Chip(inv.skill_role.clone()),
        ),
        InvocationParamRow::plain(
            "read_only",
            if inv.read_only {
                InvocationParamValue::LockTrue
            } else {
                InvocationParamValue::Bool(false)
            },
        ),
        InvocationParamRow {
            key: "model",
            value: InvocationParamValue::Text(inv.resolved_model.clone()),
            note: model_row_note(inv),
        },
    ];
    let mut defaults = Vec::new();
    append_reasoning_effort_row(inv, &mut params, &mut defaults);
    append_code_review_scope_rows(inv, cr, &mut params, &mut defaults);

    defaults.push(InvocationParamRow::with_note(
        "allow_nested_subagents",
        InvocationParamValue::Bool(inv.allow_nested_subagents),
        "enforced read-only",
    ));
    if let Some(perms) = &inv.allowed_permissions {
        defaults.push(InvocationParamRow::with_note(
            "allowed_permissions",
            InvocationParamValue::Chips(perms.clone()),
            "enforced read-only",
        ));
    }
    if !inv.actions.is_empty() {
        defaults.push(InvocationParamRow::with_note(
            "actions",
            InvocationParamValue::Chips(inv.actions.clone()),
            "from lens",
        ));
    }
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
