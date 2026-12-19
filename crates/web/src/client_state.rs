// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::hash::Hash;

use beamshift_contracts::{HarnessId, ManagerConversationSettingsDto, ProjectRecord, TabSummary};
use leptos::prelude::*;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use web_sys::Storage;

use crate::url_state::{Stage, UrlState};

const PROJECT_UI_KEY_PREFIX: &str = "beamshift:project-ui:";
const MANAGER_DRAFT_KEY_PREFIX: &str = "beamshift:manager-draft:";
const MANAGER_MODEL_PREFS_KEY: &str = "beamshift:manager-model-prefs";
const MANAGER_RAIL_MODE_KEY: &str = "beamshift:manager-rail-mode";
const MAX_RECENT_MODELS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagerRailMode {
    Expanded,
    Collapsed,
}

impl ManagerRailMode {
    const EXPANDED_STR: &'static str = "expanded";
    const COLLAPSED_STR: &'static str = "collapsed";

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Expanded => Self::EXPANDED_STR,
            Self::Collapsed => Self::COLLAPSED_STR,
        }
    }

    #[must_use]
    pub fn parse_stored(raw: &str) -> Option<Self> {
        match raw {
            Self::EXPANDED_STR => Some(Self::Expanded),
            Self::COLLAPSED_STR => Some(Self::Collapsed),
            _ => None,
        }
    }

    #[must_use]
    pub fn load() -> Option<Self> {
        local_storage()
            .and_then(|storage| storage.get_item(MANAGER_RAIL_MODE_KEY).ok().flatten())
            .and_then(|raw| Self::parse_stored(&raw))
    }

    pub fn save(self) {
        let Some(storage) = local_storage() else {
            return;
        };
        if let Err(error) = storage.set_item(MANAGER_RAIL_MODE_KEY, self.as_str()) {
            leptos::logging::warn!("could not store manager rail mode: {error:?}");
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ModelPrefKey {
    pub harness: HarnessId,
    pub id: String,
}

impl ModelPrefKey {
    pub fn matches(&self, harness: &HarnessId, model_id: &str) -> bool {
        self.harness == *harness && self.id == model_id
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerModelPrefs {
    #[serde(default, deserialize_with = "unique_values")]
    starred: Vec<ModelPrefKey>,
    #[serde(default, deserialize_with = "unique_values")]
    recent: Vec<ModelPrefKey>,
}

impl ManagerModelPrefs {
    pub fn load() -> Self {
        local_storage()
            .and_then(|storage| storage.get_item(MANAGER_MODEL_PREFS_KEY).ok().flatten())
            .map_or_else(Self::default, |raw| {
                let mut prefs: Self = serde_json::from_str(&raw).unwrap_or_else(|error| {
                    leptos::logging::warn!("discarding unreadable manager model prefs: {error}");
                    Self::default()
                });
                prefs.recent.truncate(MAX_RECENT_MODELS);
                prefs
            })
    }

    pub fn recent(&self) -> &[ModelPrefKey] {
        &self.recent
    }

    pub fn is_starred(&self, harness: &HarnessId, model_id: &str) -> bool {
        self.starred
            .iter()
            .any(|entry| entry.matches(harness, model_id))
    }

    pub fn toggle_star(&mut self, harness: HarnessId, model_id: &str) -> bool {
        if self
            .starred
            .iter()
            .any(|entry| entry.matches(&harness, model_id))
        {
            self.starred
                .retain(|entry| !entry.matches(&harness, model_id));
            self.save();
            false
        } else {
            self.starred.push(ModelPrefKey {
                harness,
                id: model_id.to_owned(),
            });
            self.save();
            true
        }
    }

    pub fn record_recent(&mut self, harness: HarnessId, model_id: &str) {
        self.recent
            .retain(|entry| !entry.matches(&harness, model_id));
        self.recent.insert(
            0,
            ModelPrefKey {
                harness,
                id: model_id.to_owned(),
            },
        );
        self.recent.truncate(MAX_RECENT_MODELS);
        self.save();
    }

    fn save(&self) {
        let Some(storage) = local_storage() else {
            return;
        };
        match serde_json::to_string(self) {
            Ok(encoded) => {
                if let Err(error) = storage.set_item(MANAGER_MODEL_PREFS_KEY, &encoded) {
                    leptos::logging::warn!("could not store manager model prefs: {error:?}");
                }
            }
            Err(error) => leptos::logging::warn!("could not encode manager model prefs: {error}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersistedManagerTarget {
    Latest,
    Selected(i64),
    NewChat,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveTabMemory {
    tab_id: Option<String>,
    vm_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectUiState {
    #[serde(default, deserialize_with = "default_when_malformed")]
    stage: Stage,
    #[serde(default, deserialize_with = "default_when_malformed")]
    last_tab_id: Option<String>,
    #[serde(default, deserialize_with = "default_when_malformed")]
    last_vm_id: Option<String>,
    #[serde(default, deserialize_with = "unique_values")]
    open_vm_ids: Vec<String>,
    #[serde(default, deserialize_with = "default_when_malformed")]
    manager_conversation_id: Option<i64>,
    #[serde(default, deserialize_with = "default_when_malformed")]
    manager_new_chat: bool,
    #[serde(default, deserialize_with = "default_when_malformed")]
    manager_selection: Option<ManagerConversationSettingsDto>,
}

impl ProjectUiState {
    pub fn load(project_id: &str) -> Self {
        local_storage()
            .and_then(|storage| storage.get_item(&storage_key(project_id)).ok().flatten())
            .map_or_else(Self::default, |raw| {
                serde_json::from_str(&raw).unwrap_or_else(|error| {
                    leptos::logging::warn!("discarding unreadable project UI state: {error}");
                    Self::default()
                })
            })
    }

    pub fn update<R>(project_id: &str, change: impl FnOnce(&mut Self) -> R) -> R {
        let mut state = Self::load(project_id);
        let before = state.clone();
        let result = change(&mut state);
        if state != before {
            state.save(project_id);
        }
        result
    }

    pub const fn stage(&self) -> Stage {
        self.stage
    }

    pub const fn set_stage(&mut self, stage: Stage) {
        self.stage = stage;
    }

    pub fn last_vm_id(&self) -> Option<&str> {
        self.last_vm_id.as_deref()
    }

    pub fn open_vm_ids(&self) -> &[String] {
        &self.open_vm_ids
    }

    pub const fn manager_target(&self) -> PersistedManagerTarget {
        if self.manager_new_chat {
            PersistedManagerTarget::NewChat
        } else if let Some(conversation_id) = self.manager_conversation_id {
            PersistedManagerTarget::Selected(conversation_id)
        } else {
            PersistedManagerTarget::Latest
        }
    }

    pub const fn manager_conversation_id(&self) -> Option<i64> {
        self.manager_conversation_id
    }

    pub const fn set_manager_conversation_id(&mut self, conversation_id: Option<i64>) {
        self.manager_conversation_id = conversation_id;
        self.manager_new_chat = false;
    }

    pub const fn set_manager_new_chat(&mut self) {
        self.manager_conversation_id = None;
        self.manager_new_chat = true;
    }

    pub const fn manager_selection(&self) -> Option<&ManagerConversationSettingsDto> {
        self.manager_selection.as_ref()
    }

    pub fn set_manager_selection(&mut self, selection: ManagerConversationSettingsDto) {
        if selection.model.trim().is_empty() {
            return;
        }
        self.manager_selection = Some(selection);
    }

    pub fn pick_tab(&self, tabs: &[TabSummary], project_id: &str) -> Option<String> {
        let project_tabs: Vec<&TabSummary> = tabs
            .iter()
            .filter(|tab| tab.owner.project_id() == Some(project_id))
            .collect();
        let by_tab_id = self
            .last_tab_id
            .as_deref()
            .and_then(|wanted| project_tabs.iter().find(|tab| tab.id == wanted));
        let by_vm_id = || {
            self.last_vm_id.as_deref().and_then(|wanted| {
                project_tabs
                    .iter()
                    .rfind(|tab| tab.vm_id.as_deref() == Some(wanted))
            })
        };
        by_tab_id
            .or_else(by_vm_id)
            .or_else(|| project_tabs.last())
            .map(|tab| tab.id.clone())
    }

    pub fn active_tab_memory(&self) -> ActiveTabMemory {
        ActiveTabMemory {
            tab_id: self.last_tab_id.clone(),
            vm_id: self.last_vm_id.clone(),
        }
    }

    pub fn restore_active_tab(&mut self, previous: ActiveTabMemory) {
        if self.last_tab_id.is_none() {
            self.last_tab_id.clone_from(&previous.tab_id);
        }
        if self.last_vm_id.is_none() && self.last_tab_id == previous.tab_id {
            self.last_vm_id = previous.vm_id;
        }
    }

    pub fn remember_active_tab(&mut self, tab: &TabSummary) {
        self.last_tab_id = Some(tab.id.clone());
        self.last_vm_id.clone_from(&tab.vm_id);
    }

    pub fn remember_open_vm(&mut self, vm_id: &str) {
        if !self.open_vm_ids.iter().any(|known| known == vm_id) {
            self.open_vm_ids.push(vm_id.to_owned());
        }
    }

    pub fn retain_open_vms(&mut self, keep: impl Fn(&str) -> bool) {
        self.open_vm_ids.retain(|vm_id| keep(vm_id));
    }

    pub fn forget_vm(&mut self, vm_id: &str) {
        self.open_vm_ids.retain(|known| known != vm_id);
        if self.last_vm_id.as_deref() == Some(vm_id) {
            self.last_vm_id = None;
        }
    }

    pub fn forget_tab(&mut self, tab: &TabSummary) {
        if self.last_tab_id.as_deref() == Some(tab.id.as_str()) {
            self.last_tab_id = None;
        }
        if let Some(vm_id) = &tab.vm_id {
            self.forget_vm(vm_id);
        }
    }

    fn save(&self, project_id: &str) {
        let Some(storage) = local_storage() else {
            return;
        };
        match serde_json::to_string(self) {
            Ok(encoded) => {
                if let Err(error) = storage.set_item(&storage_key(project_id), &encoded) {
                    leptos::logging::warn!("could not store project UI state: {error:?}");
                }
            }
            Err(error) => leptos::logging::warn!("could not encode project UI state: {error}"),
        }
    }
}

pub fn setup_project_ui_tracking(
    active_project: Memo<Option<ProjectRecord>>,
    url_state: ReadSignal<UrlState>,
    tabs: Memo<Vec<TabSummary>>,
    closed_tab_ids: StoredValue<HashSet<String>>,
) {
    let active_project_id = Memo::new(move |_| {
        active_project.with(|active| active.as_ref().map(|project| project.id.clone()))
    });

    let _stage_tracking = Effect::new(move |_| {
        let Some(project_id) = active_project_id.get() else {
            return;
        };
        let stage = url_state.with(UrlState::stage);
        ProjectUiState::update(&project_id, |state| state.stage = stage);
    });

    let _active_tab_tracking = Effect::new(move |_| {
        let Some(project_id) = active_project_id.get() else {
            return;
        };
        let Some(tab_id) = url_state.with(|state| {
            (state.stage() == Stage::Terminal)
                .then(|| state.project_tab().map(str::to_owned))
                .flatten()
        }) else {
            return;
        };
        let Some(tab) = tabs.with(|list| list.iter().find(|tab| tab.id == tab_id).cloned()) else {
            return;
        };
        ProjectUiState::update(&project_id, |state| state.remember_active_tab(&tab));
    });

    let _open_vm_tracking = Effect::new(move |_| {
        let Some(project_id) = active_project_id.get() else {
            return;
        };
        let attached_vm_ids: Vec<String> = tabs.with(|list| {
            closed_tab_ids.with_value(|closed| {
                list.iter()
                    .filter(|tab| !closed.contains(&tab.id))
                    .filter_map(|tab| tab.vm_id.clone())
                    .collect()
            })
        });
        ProjectUiState::update(&project_id, |state| {
            for vm_id in &attached_vm_ids {
                state.remember_open_vm(vm_id);
            }
        });
    });
}

pub fn load_manager_draft(project_id: &str, conversation_id: Option<i64>) -> String {
    if project_id.is_empty() {
        return String::new();
    }
    local_storage()
        .and_then(|storage| {
            storage
                .get_item(&manager_draft_key(project_id, conversation_id))
                .ok()
                .flatten()
        })
        .unwrap_or_default()
}

pub fn save_manager_draft(project_id: &str, conversation_id: Option<i64>, text: &str) {
    if project_id.is_empty() {
        return;
    }
    let Some(storage) = local_storage() else {
        return;
    };
    let key = manager_draft_key(project_id, conversation_id);
    let outcome = if text.is_empty() {
        storage.remove_item(&key)
    } else {
        storage.set_item(&key, text)
    };
    if let Err(error) = outcome {
        leptos::logging::warn!("could not update manager draft: {error:?}");
    }
}

fn manager_draft_key(project_id: &str, conversation_id: Option<i64>) -> String {
    match conversation_id {
        Some(id) => format!("{MANAGER_DRAFT_KEY_PREFIX}{project_id}:{id}"),
        None => format!("{MANAGER_DRAFT_KEY_PREFIX}{project_id}:new"),
    }
}

fn storage_key(project_id: &str) -> String {
    format!("{PROJECT_UI_KEY_PREFIX}{project_id}")
}

fn local_storage() -> Option<Storage> {
    web_sys::window().and_then(|window| window.local_storage().ok().flatten())
}

fn default_when_malformed<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    let raw = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(raw).unwrap_or_else(|error| {
        leptos::logging::warn!("ignoring unreadable stored field: {error}");
        T::default()
    }))
}

fn unique_values<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Eq + Hash + Clone,
{
    let listed: Vec<T> = default_when_malformed(deserializer)?;
    let mut seen = HashSet::new();
    Ok(listed
        .into_iter()
        .filter(|value| seen.insert(value.clone()))
        .collect())
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{
        HarnessId, InvalidHarnessId, ManagerConversationSettingsDto, ReasoningEffortLevel,
    };

    use super::{PersistedManagerTarget, ProjectUiState};

    #[test]
    fn project_ui_state_round_trips_new_chat_and_selected_targets() -> Result<(), serde_json::Error>
    {
        let mut state = ProjectUiState::default();
        assert_eq!(state.manager_target(), PersistedManagerTarget::Latest);

        state.set_manager_new_chat();
        assert_eq!(state.manager_target(), PersistedManagerTarget::NewChat);
        assert_eq!(state.manager_conversation_id(), None);
        let encoded_new = serde_json::to_string(&state)?;
        let decoded_new: ProjectUiState = serde_json::from_str(&encoded_new)?;
        assert_eq!(
            decoded_new.manager_target(),
            PersistedManagerTarget::NewChat
        );
        assert_eq!(decoded_new.manager_conversation_id(), None);

        state.set_manager_conversation_id(Some(42));
        assert_eq!(state.manager_target(), PersistedManagerTarget::Selected(42));
        let encoded_selected = serde_json::to_string(&state)?;
        let decoded_selected: ProjectUiState = serde_json::from_str(&encoded_selected)?;
        assert_eq!(
            decoded_selected.manager_target(),
            PersistedManagerTarget::Selected(42)
        );

        state.set_manager_conversation_id(None);
        assert_eq!(state.manager_target(), PersistedManagerTarget::Latest);
        Ok(())
    }

    enum SelectionTestError {
        Harness(InvalidHarnessId),
        Json(serde_json::Error),
    }

    impl std::fmt::Debug for SelectionTestError {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::Harness(err) => write!(formatter, "invalid harness id: {err}"),
                Self::Json(err) => write!(formatter, "json error: {err}"),
            }
        }
    }

    impl From<InvalidHarnessId> for SelectionTestError {
        fn from(err: InvalidHarnessId) -> Self {
            Self::Harness(err)
        }
    }

    impl From<serde_json::Error> for SelectionTestError {
        fn from(err: serde_json::Error) -> Self {
            Self::Json(err)
        }
    }

    #[test]
    fn project_ui_state_round_trips_manager_selection_and_recovers_malformed_json()
    -> Result<(), SelectionTestError> {
        let cc = HarnessId::parse("cc")?;
        let mut state = ProjectUiState::default();
        assert_eq!(state.manager_selection(), None);

        state.set_manager_selection(ManagerConversationSettingsDto {
            harness: cc.clone(),
            model: String::from("   "),
            reasoning_effort: ReasoningEffortLevel::High,
        });
        assert_eq!(state.manager_selection(), None);

        let selection = ManagerConversationSettingsDto {
            harness: cc,
            model: String::from("deepseek/deepseek-v4.1-flash-1214"),
            reasoning_effort: ReasoningEffortLevel::XHigh,
        };
        state.set_manager_selection(selection.clone());
        let encoded = serde_json::to_string(&state)?;
        let decoded: ProjectUiState = serde_json::from_str(&encoded)?;
        assert_eq!(decoded.manager_selection(), Some(&selection));

        let malformed = r#"{"stage":"manager","manager_conversation_id":11,"manager_selection":{"harness":"","model":123}}"#;
        let parsed: ProjectUiState = serde_json::from_str(malformed)?;
        assert_eq!(
            parsed.manager_target(),
            PersistedManagerTarget::Selected(11)
        );
        assert_eq!(parsed.manager_selection(), None);
        Ok(())
    }

    #[test]
    fn project_ui_state_deserializes_legacy_json_without_manager_new_chat()
    -> Result<(), serde_json::Error> {
        let legacy_selected = r#"{"stage":"manager","manager_conversation_id":17}"#;
        let parsed_selected: ProjectUiState = serde_json::from_str(legacy_selected)?;
        assert_eq!(
            parsed_selected.manager_target(),
            PersistedManagerTarget::Selected(17)
        );

        let legacy_empty = r#"{"stage":"board"}"#;
        let parsed_empty: ProjectUiState = serde_json::from_str(legacy_empty)?;
        assert_eq!(
            parsed_empty.manager_target(),
            PersistedManagerTarget::Latest
        );

        let malformed_flag =
            r#"{"stage":"manager","manager_conversation_id":9,"manager_new_chat":"nope"}"#;
        let parsed_malformed: ProjectUiState = serde_json::from_str(malformed_flag)?;
        assert_eq!(
            parsed_malformed.manager_target(),
            PersistedManagerTarget::Selected(9)
        );
        Ok(())
    }
}
