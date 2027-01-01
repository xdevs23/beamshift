// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, HashSet};

use beamshift_contracts::{GitFileGroupWire, HarnessId, TaskStatusWire, TaskTypeWire};
use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};

use crate::board_state::{LaneKey, MilestoneFilter};
use crate::board_task_type::TypeFilter;
use crate::dashboard::VmFilter;
use crate::git_panel::GitFileKey;
use crate::host_commands::RailTab;
use crate::manager::{
    ActivityConcern, ChainStableId, ExpandKey, ThinkingStableId, ToolStableId,
    TransferDestinationKind, TransferMode,
};
use crate::settings::SettingsSection;
use crate::sidepane::SidepaneTab;
use crate::supervision::SupervisionFilter;
use crate::switcher::SwitcherDialog;

use super::{
    Stage, UrlActivityOverlay, UrlBoardView, UrlDashboardView, UrlDraftOverlay, UrlGitOverlay,
    UrlImportOverlay, UrlOverlays, UrlSettingsOverlay, UrlSidepaneOverlay, UrlState,
    UrlSupervisionView, UrlTransferOverlay, WorkspaceTarget,
};

pub const MAX_URL_EXPANDED_KEYS: usize = 32;
pub const MAX_URL_SIDEPANE_TABS: usize = 32;
pub const MAX_URL_COLLAPSED_LANES: usize = 32;
pub const MAX_URL_EXPANDED_VMS: usize = 16;

const QUERY_VALUE_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'&')
    .add(b'+')
    .add(b'=')
    .add(b'?')
    .add(b'<')
    .add(b'>')
    .add(b'`');

const SUBTOKEN_ENCODE_SET: &AsciiSet = &QUERY_VALUE_ENCODE_SET.add(b',').add(b':');

fn encode_query_value(value: &str) -> String {
    utf8_percent_encode(value, QUERY_VALUE_ENCODE_SET).to_string()
}

fn encode_subtoken(value: &str) -> String {
    utf8_percent_encode(value, SUBTOKEN_ENCODE_SET).to_string()
}

fn decode_query_component(raw: &str) -> String {
    percent_decode_str(raw)
        .decode_utf8()
        .map_or_else(|_| raw.to_owned(), std::borrow::Cow::into_owned)
}

#[must_use]
pub fn normalize_expanded_keys(keys: &HashSet<ExpandKey>) -> Vec<ExpandKey> {
    let mut encoded: Vec<(String, ExpandKey)> = keys
        .iter()
        .map(|key| (encode_expand_key(key), key.clone()))
        .collect();
    encoded.sort_by(|left, right| left.0.cmp(&right.0));
    encoded.dedup_by(|left, right| left.0 == right.0);
    encoded.truncate(MAX_URL_EXPANDED_KEYS);
    encoded.into_iter().map(|(_, key)| key).collect()
}

#[must_use]
pub fn normalize_collapsed_lanes(lanes: &HashSet<LaneKey>) -> Vec<LaneKey> {
    let mut list: Vec<LaneKey> = lanes.iter().copied().collect();
    list.sort_by_key(|lane| match lane {
        LaneKey::Unassigned => (0_u8, 0_i64),
        LaneKey::Milestone(id) => (1_u8, *id),
    });
    list.dedup();
    list.truncate(MAX_URL_COLLAPSED_LANES);
    list
}

#[must_use]
pub fn normalize_expanded_vm_ids(ids: &HashSet<String>) -> Vec<String> {
    let mut list: Vec<String> = ids.iter().filter(|id| !id.is_empty()).cloned().collect();
    list.sort();
    list.dedup();
    list.truncate(MAX_URL_EXPANDED_VMS);
    list
}

pub(super) fn parse_query(raw_query: &str, active_project_id: Option<&str>) -> UrlOverlays {
    let mut raw_params = BTreeMap::<&str, &str>::new();
    for pair in raw_query.split('&').filter(|entry| !entry.is_empty()) {
        let (key, val) = pair.split_once('=').unwrap_or((pair, ""));
        if !key.is_empty() {
            *raw_params.entry(key).or_insert(val) = val;
        }
    }

    let subagent_id = raw_params
        .get("subagent")
        .and_then(|v| decode_query_component(v).parse::<i64>().ok());
    let subagent_expanded_keys = if subagent_id.is_some() {
        raw_params
            .get("sexp")
            .map_or_else(Vec::new, |v| parse_expanded_keys(v))
    } else {
        Vec::new()
    };

    UrlOverlays {
        settings: raw_params.get("settings").and_then(|v| parse_settings(v)),
        git: parse_git(&raw_params),
        import: parse_import(&raw_params),
        transfer: parse_transfer(&raw_params),
        subagent_id,
        subagent_expanded_keys,
        draft: raw_params
            .get("draft")
            .and_then(|v| parse_draft(v, active_project_id)),
        sidepane: parse_sidepane(&raw_params, active_project_id),
        switcher: raw_params.get("switcher").and_then(|v| parse_switcher(v)),
        approvals: raw_params.get("approvals").and_then(|v| parse_approvals(v)),
        activity: parse_activity(&raw_params),
        unlock: raw_params
            .get("unlock")
            .and_then(|v| HarnessId::parse(&decode_query_component(v)).ok()),
        expanded_keys: raw_params
            .get("exp")
            .map_or_else(Vec::new, |v| parse_expanded_keys(v)),
        board_view: parse_board_view(&raw_params),
        dashboard: parse_dashboard_view(&raw_params),
        supervision: parse_supervision_view(&raw_params),
    }
}

pub(super) fn serialize_query(state: &UrlState) -> String {
    let mut params = Vec::<(&'static str, String)>::new();
    serialize_chat_overlays(state, &mut params);
    serialize_stage_overlays(state, &mut params);
    serialize_global_overlays(state, &mut params);
    params.sort_by(|left, right| left.0.cmp(right.0));
    params
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

fn serialize_chat_overlays(state: &UrlState, params: &mut Vec<(&'static str, String)>) {
    let overlays = &state.overlays;
    if !state.is_chat_surface() {
        return;
    }
    if let Some(concern) = overlays.activity.open_concern {
        params.push(("activity", encode_activity_concern(concern).to_owned()));
    }
    if let Some(bg_id) = overlays
        .activity
        .background_id
        .as_deref()
        .filter(|id| !id.is_empty())
    {
        params.push(("bg", encode_query_value(bg_id)));
    }
    if !overlays.expanded_keys.is_empty() {
        let encoded = serialize_expanded_keys(&overlays.expanded_keys);
        if !encoded.is_empty() {
            params.push(("exp", encoded));
        }
    }
    if let Some(subagent_id) = overlays.subagent_id {
        params.push(("subagent", subagent_id.to_string()));
        if !overlays.subagent_expanded_keys.is_empty() {
            let encoded = serialize_expanded_keys(&overlays.subagent_expanded_keys);
            if !encoded.is_empty() {
                params.push(("sexp", encoded));
            }
        }
    }
}

fn serialize_stage_overlays(state: &UrlState, params: &mut Vec<(&'static str, String)>) {
    let overlays = &state.overlays;
    if matches!(
        state.target,
        WorkspaceTarget::Project {
            stage: Stage::Board,
            ..
        }
    ) {
        serialize_board_view(&overlays.board_view, params);
    }
    if matches!(
        state.target,
        WorkspaceTarget::Project {
            stage: Stage::Sessions,
            ..
        }
    ) && let Some(git) = overlays.git.as_ref()
    {
        params.push(("git", String::from("1")));
        if let Some(repo) = git
            .selected_repo
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            params.push(("git_repo", encode_query_value(repo)));
        }
        if let Some(file) = git.selected_file.as_ref()
            && let Some(encoded) = encode_git_file(file)
        {
            params.push(("git_file", encoded));
        }
        if !git.search_query.is_empty() {
            params.push(("git_q", encode_query_value(&git.search_query)));
        }
    }
    if matches!(state.target, WorkspaceTarget::Project { .. })
        && let Some(import) = overlays.import.as_ref()
    {
        params.push(("import", String::from("1")));
        if let Some(harness) = import.harness_filter.as_ref() {
            params.push(("import_h", encode_query_value(harness.as_str())));
        }
        if !import.search_query.is_empty() {
            params.push(("import_q", encode_query_value(&import.search_query)));
        }
    }
    if matches!(
        state.target,
        WorkspaceTarget::Project {
            stage: Stage::Supervision,
            ..
        }
    ) && let Some(raw_sup) = encode_supervision_filter(overlays.supervision.filter)
    {
        params.push(("sup", raw_sup.to_owned()));
    }
    if matches!(
        state.target,
        WorkspaceTarget::Project {
            stage: Stage::Manager,
            ..
        }
    ) && let Some(transfer) = overlays.transfer.as_ref()
    {
        params.push(("transfer", transfer.conversation_id.to_string()));
        if transfer.destination == TransferDestinationKind::NewProject {
            params.push(("transfer_dest", String::from("new")));
        }
        if transfer.mode == TransferMode::Fork {
            params.push(("transfer_mode", String::from("fork")));
        }
        if transfer.destination == TransferDestinationKind::Existing
            && let Some(target_pid) = transfer
                .target_project_id
                .as_deref()
                .filter(|id| !id.is_empty())
        {
            params.push(("transfer_to", encode_query_value(target_pid)));
        }
    }
    if state.is_dashboard() {
        serialize_dashboard_view(&overlays.dashboard, params);
    }
}

fn serialize_dashboard_view(view: &UrlDashboardView, params: &mut Vec<(&'static str, String)>) {
    if !view.expanded_vm_ids.is_empty() {
        let mut vms: Vec<String> = view
            .expanded_vm_ids
            .iter()
            .filter(|id| !id.is_empty())
            .cloned()
            .collect();
        vms.sort();
        vms.dedup();
        vms.truncate(MAX_URL_EXPANDED_VMS);
        if !vms.is_empty() {
            let encoded: Vec<String> = vms.iter().map(|id| encode_subtoken(id)).collect();
            params.push(("vm", encoded.join(",")));
        }
    }
    if let Some(filter) = encode_vm_filter(view.vm_filter) {
        params.push(("vm_filter", filter.to_owned()));
    }
}

fn serialize_global_overlays(state: &UrlState, params: &mut Vec<(&'static str, String)>) {
    let overlays = &state.overlays;
    let active_pid = state.project_id();
    if let Some(tab) = overlays.approvals {
        params.push(("approvals", encode_approvals(tab).to_owned()));
    }
    if let Some(draft) = overlays.draft.as_ref() {
        params.push(("draft", encode_draft(draft, active_pid)));
    }
    if let Some(settings) = overlays.settings.as_ref() {
        params.push(("settings", encode_settings(settings)));
    }
    if !is_sidepane_redundant_with_board_path(state) && !overlays.sidepane.is_empty() {
        params.push((
            "sp",
            if overlays.sidepane.open {
                String::from("1")
            } else {
                String::from("0")
            },
        ));
        if !overlays.sidepane.tabs.is_empty() {
            let mut deduped = Vec::<SidepaneTab>::new();
            for tab in &overlays.sidepane.tabs {
                if deduped.len() >= MAX_URL_SIDEPANE_TABS {
                    break;
                }
                if !deduped.contains(tab) {
                    deduped.push(tab.clone());
                }
            }
            let encoded_tabs: Vec<String> = deduped
                .iter()
                .map(|tab| encode_sidepane_tab(tab, active_pid))
                .collect();
            params.push(("sp_tabs", encoded_tabs.join(",")));
            if let Some(active) = overlays.sidepane.active.as_ref()
                && deduped.first() != Some(active)
                && deduped.contains(active)
            {
                params.push(("sp_active", encode_sidepane_tab(active, active_pid)));
            }
        }
    }
    if let Some(switcher) = overlays.switcher {
        params.push(("switcher", encode_switcher(switcher).to_owned()));
    }
    if let Some(unlock) = overlays.unlock.as_ref() {
        params.push(("unlock", encode_query_value(unlock.as_str())));
    }
}

fn is_sidepane_redundant_with_board_path(state: &UrlState) -> bool {
    let WorkspaceTarget::Project {
        id,
        stage: Stage::Board,
        board_item: Some(item),
        ..
    } = &state.target
    else {
        return false;
    };
    let sp = &state.overlays.sidepane;
    if !sp.open || sp.tabs.len() != 1 {
        return false;
    }
    let expected = SidepaneTab::from_board_item(id.clone(), *item);
    sp.tabs.first() == Some(&expected)
        && (sp.active.is_none() || sp.active.as_ref() == Some(&expected))
}

fn parse_settings(raw: &str) -> Option<UrlSettingsOverlay> {
    let decoded = decode_query_component(raw);
    let (section_str, item_str) = decoded
        .split_once(':')
        .map_or((decoded.as_str(), None), |(s, id)| (s, Some(id)));
    let section = match section_str {
        "roles" => SettingsSection::Roles,
        "links" => SettingsSection::Links,
        "appearance" | "1" => SettingsSection::Appearance,
        "harnesses" => SettingsSection::Harnesses,
        "models" => SettingsSection::Models,
        _ => return None,
    };
    let selected_item_id = match section {
        SettingsSection::Roles | SettingsSection::Links => {
            item_str.and_then(|id| id.parse::<i64>().ok())
        }
        SettingsSection::Appearance | SettingsSection::Harnesses | SettingsSection::Models => None,
    };
    Some(UrlSettingsOverlay {
        section,
        selected_item_id,
    })
}

fn encode_settings(settings: &UrlSettingsOverlay) -> String {
    let base = match settings.section {
        SettingsSection::Roles => "roles",
        SettingsSection::Links => "links",
        SettingsSection::Appearance => "appearance",
        SettingsSection::Harnesses => "harnesses",
        SettingsSection::Models => "models",
    };
    match (settings.section, settings.selected_item_id) {
        (SettingsSection::Roles | SettingsSection::Links, Some(id)) => format!("{base}:{id}"),
        _ => base.to_owned(),
    }
}

fn parse_git(params: &BTreeMap<&str, &str>) -> Option<UrlGitOverlay> {
    let open = params
        .get("git")
        .is_some_and(|v| matches!(*v, "1" | "true" | ""));
    if !open {
        return None;
    }
    let selected_repo = params
        .get("git_repo")
        .map(|v| decode_query_component(v))
        .filter(|v| !v.is_empty());
    let selected_file = params.get("git_file").and_then(|v| parse_git_file(v));
    let search_query = params
        .get("git_q")
        .map(|v| decode_query_component(v))
        .unwrap_or_default();
    Some(UrlGitOverlay {
        selected_repo,
        selected_file,
        search_query,
    })
}

fn parse_git_file(raw: &str) -> Option<GitFileKey> {
    let (group_raw, path_raw) = raw.split_once(':')?;
    let group = match group_raw {
        "c" | "conflict" => GitFileGroupWire::Conflict,
        "s" | "staged" => GitFileGroupWire::Staged,
        "u" | "unstaged" => GitFileGroupWire::Unstaged,
        "t" | "untracked" => GitFileGroupWire::Untracked,
        _ => return None,
    };
    let path = decode_query_component(path_raw);
    if path.is_empty() {
        return None;
    }
    Some(GitFileKey {
        group,
        path,
        old_path: None,
    })
}

fn encode_git_file(key: &GitFileKey) -> Option<String> {
    if key.path.is_empty() {
        return None;
    }
    let prefix = match key.group {
        GitFileGroupWire::Conflict => "c",
        GitFileGroupWire::Staged => "s",
        GitFileGroupWire::Unstaged => "u",
        GitFileGroupWire::Untracked => "t",
        GitFileGroupWire::Unknown => return None,
    };
    Some(format!("{prefix}:{}", encode_query_value(&key.path)))
}

fn parse_import(params: &BTreeMap<&str, &str>) -> Option<UrlImportOverlay> {
    let open = params
        .get("import")
        .is_some_and(|v| matches!(*v, "1" | "true" | ""));
    if !open {
        return None;
    }
    let harness_filter = params
        .get("import_h")
        .and_then(|v| HarnessId::parse(&decode_query_component(v)).ok());
    let search_query = params
        .get("import_q")
        .map(|v| decode_query_component(v))
        .unwrap_or_default();
    Some(UrlImportOverlay {
        harness_filter,
        search_query,
    })
}

fn parse_transfer(params: &BTreeMap<&str, &str>) -> Option<UrlTransferOverlay> {
    let conversation_id = params
        .get("transfer")
        .and_then(|v| decode_query_component(v).parse::<i64>().ok())?;
    let mode = match params.get("transfer_mode").copied() {
        Some("fork") => TransferMode::Fork,
        _ => TransferMode::Move,
    };
    let destination = match params.get("transfer_dest").copied() {
        Some("new") => TransferDestinationKind::NewProject,
        _ => TransferDestinationKind::Existing,
    };
    let target_project_id = if destination == TransferDestinationKind::Existing {
        params
            .get("transfer_to")
            .map(|v| decode_query_component(v))
            .filter(|id| !id.is_empty())
    } else {
        None
    };
    Some(UrlTransferOverlay {
        conversation_id,
        mode,
        destination,
        target_project_id,
    })
}

fn parse_draft(raw: &str, active_project_id: Option<&str>) -> Option<UrlDraftOverlay> {
    if let Some(rest) = raw.strip_prefix("p:") {
        let (encoded_pid, raw_id) = rest.split_once(':')?;
        let project_id = decode_query_component(encoded_pid);
        let draft_id = raw_id.parse::<i64>().ok()?;
        if project_id.is_empty() {
            return None;
        }
        return Some(UrlDraftOverlay {
            project_id,
            draft_id,
        });
    }
    let draft_id = raw.parse::<i64>().ok()?;
    let project_id = active_project_id?.to_owned();
    Some(UrlDraftOverlay {
        project_id,
        draft_id,
    })
}

fn encode_draft(draft: &UrlDraftOverlay, active_project_id: Option<&str>) -> String {
    if active_project_id == Some(draft.project_id.as_str()) {
        draft.draft_id.to_string()
    } else {
        format!(
            "p:{}:{}",
            encode_subtoken(&draft.project_id),
            draft.draft_id
        )
    }
}

fn parse_sidepane(
    params: &BTreeMap<&str, &str>,
    active_project_id: Option<&str>,
) -> UrlSidepaneOverlay {
    let mut tabs = Vec::<SidepaneTab>::new();
    if let Some(raw_tabs) = params.get("sp_tabs") {
        for token in raw_tabs.split(',').filter(|part| !part.is_empty()) {
            if tabs.len() >= MAX_URL_SIDEPANE_TABS {
                break;
            }
            if let Some(tab) = parse_sidepane_tab(token, active_project_id)
                && !tabs.contains(&tab)
            {
                tabs.push(tab);
            }
        }
    }

    let open = match params.get("sp").copied() {
        Some("1" | "true") => true,
        Some("0" | "false") => false,
        _ => !tabs.is_empty(),
    };

    if !open && tabs.is_empty() {
        return UrlSidepaneOverlay::default();
    }

    let active = params
        .get("sp_active")
        .and_then(|raw| parse_sidepane_tab(raw, active_project_id))
        .filter(|tab| tabs.contains(tab))
        .or_else(|| tabs.first().cloned());

    UrlSidepaneOverlay { open, tabs, active }
}

fn parse_sidepane_tab(raw: &str, active_project_id: Option<&str>) -> Option<SidepaneTab> {
    if let Some(rest) = raw.strip_prefix("p:") {
        let (encoded_pid, kind_rest) = rest.split_once(':')?;
        let project_id = decode_query_component(encoded_pid);
        if project_id.is_empty() {
            return None;
        }
        return parse_sidepane_tab_kind(kind_rest, project_id);
    }
    let project_id = active_project_id?.to_owned();
    parse_sidepane_tab_kind(raw, project_id)
}

fn parse_sidepane_tab_kind(raw: &str, project_id: String) -> Option<SidepaneTab> {
    if raw == "new-m" {
        return Some(SidepaneTab::CreateMilestone { project_id });
    }
    if let Some(raw_id) = raw.strip_prefix("t:") {
        let task_id = raw_id.parse::<i64>().ok()?;
        return Some(SidepaneTab::Task {
            project_id,
            task_id,
        });
    }
    if let Some(raw_id) = raw.strip_prefix("m:") {
        let milestone_id = raw_id.parse::<i64>().ok()?;
        return Some(SidepaneTab::Milestone {
            project_id,
            milestone_id,
        });
    }
    None
}

fn encode_sidepane_tab(tab: &SidepaneTab, active_project_id: Option<&str>) -> String {
    let suffix = match tab {
        SidepaneTab::Task { task_id, .. } => format!("t:{task_id}"),
        SidepaneTab::Milestone { milestone_id, .. } => format!("m:{milestone_id}"),
        SidepaneTab::CreateMilestone { .. } => String::from("new-m"),
    };
    if active_project_id == Some(tab.project_id()) {
        suffix
    } else {
        format!("p:{}:{suffix}", encode_subtoken(tab.project_id()))
    }
}

fn parse_switcher(raw: &str) -> Option<SwitcherDialog> {
    match raw {
        "projects" => Some(SwitcherDialog::AllProjects),
        "sessions" => Some(SwitcherDialog::AllSessions),
        _ => None,
    }
}

const fn encode_switcher(dialog: SwitcherDialog) -> &'static str {
    match dialog {
        SwitcherDialog::AllProjects => "projects",
        SwitcherDialog::AllSessions => "sessions",
    }
}

fn parse_approvals(raw: &str) -> Option<RailTab> {
    match raw {
        "open" | "1" => Some(RailTab::Open),
        "recent" => Some(RailTab::Recent),
        _ => None,
    }
}

const fn encode_approvals(tab: RailTab) -> &'static str {
    match tab {
        RailTab::Open => "open",
        RailTab::Recent => "recent",
    }
}

fn parse_activity(params: &BTreeMap<&str, &str>) -> UrlActivityOverlay {
    let open_concern = params.get("activity").and_then(|v| match *v {
        "code_reviews" => Some(ActivityConcern::CodeReviews),
        "subagents" => Some(ActivityConcern::Subagents),
        "workflows" => Some(ActivityConcern::Workflows),
        "background" => Some(ActivityConcern::Background),
        _ => None,
    });
    let background_id = params
        .get("bg")
        .map(|v| decode_query_component(v))
        .filter(|id| !id.is_empty());
    UrlActivityOverlay {
        open_concern,
        background_id,
    }
}

const fn encode_activity_concern(concern: ActivityConcern) -> &'static str {
    match concern {
        ActivityConcern::CodeReviews => "code_reviews",
        ActivityConcern::Subagents => "subagents",
        ActivityConcern::Workflows => "workflows",
        ActivityConcern::Background => "background",
    }
}

fn parse_expanded_keys(raw: &str) -> Vec<ExpandKey> {
    let mut keys = HashSet::new();
    for token in raw.split(',').filter(|part| !part.is_empty()) {
        if let Some(parsed) = parse_expand_key(token) {
            keys.extend(std::iter::once(parsed));
        }
    }
    normalize_expanded_keys(&keys)
}

fn serialize_expanded_keys(keys: &[ExpandKey]) -> String {
    let mut encoded: Vec<String> = keys.iter().map(encode_expand_key).collect();
    encoded.sort();
    encoded.dedup();
    encoded.truncate(MAX_URL_EXPANDED_KEYS);
    encoded.join(",")
}

fn encode_tool_stable_id(id: &ToolStableId) -> String {
    match id {
        ToolStableId::Call(call_id) => format!("c:{}", encode_subtoken(call_id)),
        ToolStableId::Block(block_id) => format!("b:{block_id}"),
    }
}

fn parse_tool_stable_id(raw: &str) -> Option<ToolStableId> {
    if let Some(rest) = raw.strip_prefix("c:") {
        let decoded = decode_query_component(rest);
        return (!decoded.is_empty()).then_some(ToolStableId::Call(decoded));
    }
    if let Some(rest) = raw.strip_prefix("b:") {
        return rest.parse::<i64>().ok().map(ToolStableId::Block);
    }
    None
}

fn encode_thinking_stable_id(id: &ThinkingStableId) -> String {
    match id {
        ThinkingStableId::TurnSlot {
            turn_anchor,
            ordinal,
        } => format!("s:{turn_anchor}:{ordinal}"),
        ThinkingStableId::Tool(tool) => format!("t:{}", encode_tool_stable_id(tool)),
    }
}

fn parse_thinking_stable_id(raw: &str) -> Option<ThinkingStableId> {
    if let Some(rest) = raw.strip_prefix("s:") {
        let (anchor_str, ordinal_str) = rest.split_once(':')?;
        let turn_anchor = anchor_str.parse::<i64>().ok()?;
        let ordinal = ordinal_str.parse::<usize>().ok()?;
        return Some(ThinkingStableId::TurnSlot {
            turn_anchor,
            ordinal,
        });
    }
    if let Some(rest) = raw.strip_prefix("t:") {
        return parse_tool_stable_id(rest).map(ThinkingStableId::Tool);
    }
    None
}

fn encode_chain_stable_id(id: &ChainStableId) -> String {
    match id {
        ChainStableId::Tool(tool) => format!("t:{}", encode_tool_stable_id(tool)),
        ChainStableId::Thinking(thinking) => format!("h:{}", encode_thinking_stable_id(thinking)),
    }
}

fn parse_chain_stable_id(raw: &str) -> Option<ChainStableId> {
    if let Some(rest) = raw.strip_prefix("t:") {
        return parse_tool_stable_id(rest).map(ChainStableId::Tool);
    }
    if let Some(rest) = raw.strip_prefix("h:") {
        return parse_thinking_stable_id(rest).map(ChainStableId::Thinking);
    }
    None
}

fn encode_expand_key(key: &ExpandKey) -> String {
    match key {
        ExpandKey::Chain(chain) => format!("C:{}", encode_chain_stable_id(chain)),
        ExpandKey::ErrorGroup(tool) => format!("E:{}", encode_tool_stable_id(tool)),
        ExpandKey::ThinkingStep(thinking) => format!("H:{}", encode_thinking_stable_id(thinking)),
        ExpandKey::Tool(tool) => format!("T:{}", encode_tool_stable_id(tool)),
        ExpandKey::SchemaBatch(tool) => format!("S:{}", encode_tool_stable_id(tool)),
        ExpandKey::MilestoneRaw(tool) => format!("M:{}", encode_tool_stable_id(tool)),
        ExpandKey::SkillInjection(block_id) => format!("I:{block_id}"),
        ExpandKey::SystemNotice(block_id) => format!("N:{block_id}"),
        ExpandKey::CodeReviewOpen(group_id) => format!("RO:{group_id}"),
        ExpandKey::CodeReviewClosed(group_id) => format!("RC:{group_id}"),
        ExpandKey::CodeReviewSkipped(group_id) => format!("K:{group_id}"),
        ExpandKey::InvocationClosed(subagent_id) => format!("IC:{subagent_id}"),
        ExpandKey::InvocationRawJson(subagent_id) => format!("IJ:{subagent_id}"),
        ExpandKey::InvocationDefaults(subagent_id) => format!("ID:{subagent_id}"),
    }
}

fn parse_expand_key(raw: &str) -> Option<ExpandKey> {
    if let Some(rest) = raw.strip_prefix("C:") {
        return parse_chain_stable_id(rest).map(ExpandKey::Chain);
    }
    if let Some(rest) = raw.strip_prefix("E:") {
        return parse_tool_stable_id(rest).map(ExpandKey::ErrorGroup);
    }
    if let Some(rest) = raw.strip_prefix("H:") {
        return parse_thinking_stable_id(rest).map(ExpandKey::ThinkingStep);
    }
    if let Some(rest) = raw.strip_prefix("T:") {
        return parse_tool_stable_id(rest).map(ExpandKey::Tool);
    }
    if let Some(rest) = raw.strip_prefix("S:") {
        return parse_tool_stable_id(rest).map(ExpandKey::SchemaBatch);
    }
    if let Some(rest) = raw.strip_prefix("M:") {
        return parse_tool_stable_id(rest).map(ExpandKey::MilestoneRaw);
    }
    if let Some(rest) = raw.strip_prefix("IC:") {
        return rest.parse::<i64>().ok().map(ExpandKey::InvocationClosed);
    }
    if let Some(rest) = raw.strip_prefix("IJ:") {
        return rest.parse::<i64>().ok().map(ExpandKey::InvocationRawJson);
    }
    if let Some(rest) = raw.strip_prefix("ID:") {
        return rest.parse::<i64>().ok().map(ExpandKey::InvocationDefaults);
    }
    if let Some(rest) = raw.strip_prefix("I:") {
        return rest.parse::<i64>().ok().map(ExpandKey::SkillInjection);
    }
    if let Some(rest) = raw.strip_prefix("N:") {
        return rest.parse::<i64>().ok().map(ExpandKey::SystemNotice);
    }
    if let Some(rest) = raw.strip_prefix("RO:") {
        return rest.parse::<i64>().ok().map(ExpandKey::CodeReviewOpen);
    }
    if let Some(rest) = raw.strip_prefix("RC:") {
        return rest.parse::<i64>().ok().map(ExpandKey::CodeReviewClosed);
    }
    if let Some(rest) = raw.strip_prefix("R:") {
        return rest.parse::<i64>().ok().map(ExpandKey::CodeReviewOpen);
    }
    if let Some(rest) = raw.strip_prefix("K:") {
        return rest.parse::<i64>().ok().map(ExpandKey::CodeReviewSkipped);
    }
    None
}

fn parse_board_view(params: &BTreeMap<&str, &str>) -> UrlBoardView {
    let query = params
        .get("bq")
        .map(|v| decode_query_component(v))
        .unwrap_or_default();
    let milestone = params.get("bm").map_or(MilestoneFilter::All, |v| match *v {
        "u" => MilestoneFilter::Lane(LaneKey::Unassigned),
        other => other
            .parse::<i64>()
            .ok()
            .map_or(MilestoneFilter::All, |id| {
                MilestoneFilter::Lane(LaneKey::Milestone(id))
            }),
    });
    let task_type = params.get("bt").map_or(TypeFilter::All, |v| match *v {
        "bug" => TypeFilter::Only(TaskTypeWire::Bug),
        "feature" => TypeFilter::Only(TaskTypeWire::Feature),
        "todo" => TypeFilter::Only(TaskTypeWire::Todo),
        "chore" => TypeFilter::Only(TaskTypeWire::Chore),
        "research" => TypeFilter::Only(TaskTypeWire::Research),
        _ => TypeFilter::All,
    });
    let blocked_only = params.get("bb").is_some_and(|v| matches!(*v, "1" | "true"));
    let review_only = params.get("br").is_some_and(|v| matches!(*v, "1" | "true"));
    let phone_status = params
        .get("bs")
        .map_or(TaskStatusWire::Recorded, |v| match *v {
            "ready" => TaskStatusWire::Ready,
            "in_progress" => TaskStatusWire::InProgress,
            "in_review" => TaskStatusWire::InReview,
            "done" => TaskStatusWire::Done,
            _ => TaskStatusWire::Recorded,
        });
    let collapsed_lanes = params.get("bc").map_or_else(Vec::new, |v| {
        let mut set = HashSet::new();
        for token in v.split(',').filter(|part| !part.is_empty()) {
            let parsed = if token == "u" {
                Some(LaneKey::Unassigned)
            } else {
                token.parse::<i64>().ok().map(LaneKey::Milestone)
            };
            if let Some(lane) = parsed {
                set.extend(std::iter::once(lane));
            }
        }
        normalize_collapsed_lanes(&set)
    });

    UrlBoardView {
        query,
        milestone,
        task_type,
        blocked_only,
        review_only,
        phone_status,
        collapsed_lanes,
    }
}

fn serialize_board_view(view: &UrlBoardView, params: &mut Vec<(&'static str, String)>) {
    if view.blocked_only {
        params.push(("bb", String::from("1")));
    }
    if !view.collapsed_lanes.is_empty() {
        let set: HashSet<LaneKey> = view.collapsed_lanes.iter().copied().collect();
        let normalized = normalize_collapsed_lanes(&set);
        let encoded: Vec<String> = normalized
            .into_iter()
            .map(|lane| match lane {
                LaneKey::Unassigned => String::from("u"),
                LaneKey::Milestone(id) => id.to_string(),
            })
            .collect();
        if !encoded.is_empty() {
            params.push(("bc", encoded.join(",")));
        }
    }
    match view.milestone {
        MilestoneFilter::All => {}
        MilestoneFilter::Lane(LaneKey::Unassigned) => params.push(("bm", String::from("u"))),
        MilestoneFilter::Lane(LaneKey::Milestone(id)) => params.push(("bm", id.to_string())),
    }
    if !view.query.is_empty() {
        params.push(("bq", encode_query_value(&view.query)));
    }
    if view.review_only {
        params.push(("br", String::from("1")));
    }
    match view.phone_status {
        TaskStatusWire::Ready => params.push(("bs", String::from("ready"))),
        TaskStatusWire::InProgress => params.push(("bs", String::from("in_progress"))),
        TaskStatusWire::InReview => params.push(("bs", String::from("in_review"))),
        TaskStatusWire::Done => params.push(("bs", String::from("done"))),
        TaskStatusWire::Recorded | TaskStatusWire::Unknown => {}
    }
    if let TypeFilter::Only(task_type) = view.task_type
        && task_type != TaskTypeWire::Unknown
    {
        params.push(("bt", task_type.as_str().to_owned()));
    }
}

fn parse_dashboard_view(params: &BTreeMap<&str, &str>) -> UrlDashboardView {
    let vm_filter = params.get("vm_filter").map_or(VmFilter::All, |v| match *v {
        "attention" => VmFilter::NeedsAttention,
        "healthy" => VmFilter::Healthy,
        _ => VmFilter::All,
    });
    let expanded_vm_ids = params.get("vm").map_or_else(Vec::new, |v| {
        let mut set = HashSet::new();
        for token in v.split(',').filter(|part| !part.is_empty()) {
            let decoded = decode_query_component(token);
            if !decoded.is_empty() {
                set.extend(std::iter::once(decoded));
            }
        }
        normalize_expanded_vm_ids(&set)
    });
    UrlDashboardView {
        vm_filter,
        expanded_vm_ids,
    }
}

const fn encode_vm_filter(filter: VmFilter) -> Option<&'static str> {
    match filter {
        VmFilter::All => None,
        VmFilter::NeedsAttention => Some("attention"),
        VmFilter::Healthy => Some("healthy"),
    }
}

fn parse_supervision_view(params: &BTreeMap<&str, &str>) -> UrlSupervisionView {
    let filter = params
        .get("sup")
        .map_or(SupervisionFilter::All, |v| match *v {
            "active" => SupervisionFilter::Active,
            "approvals" => SupervisionFilter::Approvals,
            _ => SupervisionFilter::All,
        });
    UrlSupervisionView { filter }
}

const fn encode_supervision_filter(filter: SupervisionFilter) -> Option<&'static str> {
    match filter {
        SupervisionFilter::All => None,
        SupervisionFilter::Active => Some("active"),
        SupervisionFilter::Approvals => Some("approvals"),
    }
}
