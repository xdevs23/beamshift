// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;

use beamshift_contracts::ReasoningEffortLevel;
use beamshift_harness::{
    ChildProcess, DriverError, HarnessDiscovery, HarnessModel, HarnessModelAlias,
    finalize_model_aliases, parse_effort_token, pick_preferred_effort, record_model_alias,
    sort_and_dedup_efforts,
};
use tracing::warn;

use crate::protocol::{
    CodexModel, JsonRpcRequestOut, ModelListParams, ModelListResponse, initialize_app_server,
    non_empty_trimmed, query_codex_skills, spawn_codex_app_server, wait_for_rpc_response,
};

pub(crate) async fn discover_codex(program: OsString) -> Result<HarnessDiscovery, DriverError> {
    let mut child = spawn_codex_app_server(&program, None, None)?;
    let outcome = discover_codex_from_child(&mut child).await;
    child.terminate().await;
    outcome
}

async fn discover_codex_from_child(
    child: &mut ChildProcess,
) -> Result<HarnessDiscovery, DriverError> {
    let mut next_id = 1_u64;
    initialize_app_server(child, next_id).await?;
    next_id += 1;

    let mut cursor: Option<String> = None;
    let mut seen_cursors = BTreeSet::new();
    let mut raw_models = Vec::new();

    loop {
        let request_id = next_id;
        next_id += 1;
        let request = JsonRpcRequestOut {
            id: request_id,
            method: "model/list",
            params: ModelListParams {
                cursor: cursor.clone(),
            },
        };
        child.send_json(&request)?;
        let value = wait_for_rpc_response(child, request_id).await?;
        let page: ModelListResponse =
            serde_json::from_value(value).map_err(|source| DriverError::Deserialize { source })?;
        raw_models.extend(page.data);

        match page.next_cursor.and_then(|next| non_empty_trimmed(&next)) {
            Some(next) => {
                if !seen_cursors.insert(next.clone()) {
                    return Err(DriverError::Protocol {
                        message: format!("codex model/list repeated pagination cursor '{next}'"),
                    });
                }
                cursor = Some(next);
            }
            None => break,
        }
    }

    let (models, model_aliases) = parse_discovered_codex(raw_models);
    let commands = match query_codex_skills(child, next_id, Vec::new()).await {
        Ok((commands, _)) => Some(commands),
        Err(err) => {
            warn!(
                error = %err,
                "codex skills/list failed during discovery; preserving cached catalog commands"
            );
            None
        }
    };
    Ok(HarnessDiscovery {
        models,
        commands,
        model_aliases,
    })
}

#[must_use]
pub(crate) fn parse_discovered_codex(
    models: Vec<CodexModel>,
) -> (Vec<HarnessModel>, Vec<HarnessModelAlias>) {
    let mut seen_ids = BTreeSet::new();
    let mut aliases = BTreeMap::new();
    let mut defaults = Vec::new();
    let mut others = Vec::new();

    for entry in models {
        let entry_id = non_empty_trimmed(&entry.id);
        let entry_model = non_empty_trimmed(&entry.model);
        if let (Some(wire_alias), Some(resolved_model)) =
            (entry_id.as_deref(), entry_model.as_deref())
        {
            record_model_alias(&mut aliases, wire_alias, resolved_model);
        }
        if entry.hidden {
            continue;
        }
        let Some(id) = entry_model.or(entry_id) else {
            continue;
        };
        if !seen_ids.insert(id.clone()) {
            continue;
        }
        let name = non_empty_trimmed(&entry.display_name).unwrap_or_else(|| id.clone());
        let preferred = entry
            .default_reasoning_effort
            .as_deref()
            .and_then(parse_effort_token);
        let mut supported_efforts: Vec<ReasoningEffortLevel> = entry
            .supported_reasoning_efforts
            .iter()
            .filter_map(|option| parse_effort_token(&option.reasoning_effort))
            .collect();
        if supported_efforts.is_empty()
            && let Some(level) = preferred
        {
            supported_efforts.push(level);
        }
        sort_and_dedup_efforts(&mut supported_efforts);
        let default_effort = if supported_efforts.is_empty() {
            ReasoningEffortLevel::Unknown
        } else {
            pick_preferred_effort(&supported_efforts, preferred)
        };
        let model = HarnessModel {
            id,
            name,
            provider: None,
            context: None,
            default_effort,
            supported_efforts,
        };
        if entry.is_default {
            defaults.push(model);
        } else {
            others.push(model);
        }
    }

    defaults.extend(others);
    (defaults, finalize_model_aliases(aliases))
}
