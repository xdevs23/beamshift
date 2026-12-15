// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    CreateProjectRequest, ManagerTransferModeWire, TransferManagerConversationRequest,
};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::HtmlElement;

use super::{
    DestinationKind, TransferCompleted, TransferFormState, TransferModalCtx, TransferMode,
};
use crate::api;
use crate::project_create_fields::ProjectCreateDraft;

enum ResolvedTarget {
    Existing { id: String, name: String },
    Create(CreateProjectRequest),
}

struct TransferAttempt {
    attempt_id: u64,
    source_pid: String,
    conv_id: i64,
    mode: TransferMode,
}

fn build_target_plan(
    ctx: TransferModalCtx,
    st: TransferFormState,
    source_pid: &str,
) -> Result<ResolvedTarget, &'static str> {
    match st.destination.get_untracked() {
        DestinationKind::Existing => {
            let selected_id = st
                .selected_project_id
                .get_untracked()
                .ok_or("Select a target project.")?;
            if selected_id == source_pid {
                return Err("Choose a different target project.");
            }
            let target_name = ctx
                .projects
                .with_untracked(|list| {
                    list.iter()
                        .find(|project| project.id == selected_id)
                        .map(|project| project.name.clone())
                })
                .ok_or("Selected project is no longer available.")?;
            Ok(ResolvedTarget::Existing {
                id: selected_id,
                name: target_name,
            })
        }
        DestinationKind::NewProject => st
            .new_project
            .with_untracked(ProjectCreateDraft::build_request)
            .map(ResolvedTarget::Create),
    }
}

fn is_attempt_active(
    ctx: TransferModalCtx,
    st: TransferFormState,
    attempt: &TransferAttempt,
) -> bool {
    !st.transfer_attempt_id.is_disposed()
        && st.transfer_attempt_id.get_untracked() == attempt.attempt_id
        && !ctx.modal_conv_id.is_disposed()
        && ctx.modal_conv_id.get_untracked() == Some(attempt.conv_id)
        && ctx.source_project_id.try_get_untracked().as_deref() == Some(attempt.source_pid.as_str())
}

pub(super) fn submit_transfer(
    ctx: TransferModalCtx,
    st: TransferFormState,
    conv_id: i64,
    return_focus: StoredValue<Option<HtmlElement>, LocalStorage>,
) {
    if st.submitting.get_untracked() {
        return;
    }
    let source_pid = ctx.source_project_id.get_untracked();
    if source_pid.is_empty() {
        return;
    }
    let mode = st.mode.get_untracked();
    let plan = match build_target_plan(ctx, st, &source_pid) {
        Ok(plan) => plan,
        Err(message) => {
            st.form_error.set(Some(String::from(message)));
            return;
        }
    };
    let attempt_id = st.transfer_attempt_id.get_untracked().wrapping_add(1);
    st.transfer_attempt_id.set(attempt_id);
    st.form_error.set(None);
    st.submitting.set(true);
    ctx.transferring_targets
        .maybe_update(|pending| pending.insert((source_pid.clone(), conv_id)));

    let attempt = TransferAttempt {
        attempt_id,
        source_pid,
        conv_id,
        mode,
    };

    spawn_local(async move {
        let result = run_transfer_flow(ctx, st, &attempt, plan).await;
        if !ctx.transferring_targets.is_disposed() {
            ctx.transferring_targets
                .maybe_update(|pending| pending.remove(&(attempt.source_pid.clone(), conv_id)));
        }
        let still_active = is_attempt_active(ctx, st, &attempt);
        if still_active && !st.submitting.is_disposed() {
            st.submitting.set(false);
        }
        match result {
            Ok(mut completed) => {
                completed.should_navigate = still_active;
                if still_active && return_focus.try_update_value(Option::take).is_none() {
                    web_sys::console::debug_1(&"transfer modal return focus disposed".into());
                }
                ctx.on_transferred.run(completed);
            }
            Err(message) => {
                if still_active && !st.form_error.is_disposed() {
                    st.form_error.set(Some(message));
                }
            }
        }
    });
}

async fn run_transfer_flow(
    ctx: TransferModalCtx,
    st: TransferFormState,
    attempt: &TransferAttempt,
    plan: ResolvedTarget,
) -> Result<TransferCompleted, String> {
    let (target_project_id, target_project_name, created_new) = match plan {
        ResolvedTarget::Existing { id, name } => (id, name, false),
        ResolvedTarget::Create(create_req) => {
            let created = api::create_project(&create_req)
                .await
                .map_err(|err| err.to_string())?;
            let id = created.id.clone();
            let name = created.name.clone();
            ctx.on_register_project.run(created);
            (id, name, true)
        }
    };
    let request = TransferManagerConversationRequest {
        target_project_id: target_project_id.clone(),
        mode: ManagerTransferModeWire::from(attempt.mode),
    };
    match api::transfer_manager_conversation(&attempt.source_pid, attempt.conv_id, &request).await {
        Ok(resp) => Ok(TransferCompleted {
            mode: attempt.mode,
            source_project_id: attempt.source_pid.clone(),
            source_conv_id: attempt.conv_id,
            target_project_id,
            target_project_name,
            conversation: resp.conversation,
            demoted_messages: resp.demoted_messages,
            demoted_attachments: resp.demoted_attachments,
            should_navigate: false,
        }),
        Err(err) => {
            if created_new && is_attempt_active(ctx, st, attempt) && !st.destination.is_disposed() {
                st.selected_project_id.set(Some(target_project_id));
                st.destination.set(DestinationKind::Existing);
            }
            Err(err.to_string())
        }
    }
}
