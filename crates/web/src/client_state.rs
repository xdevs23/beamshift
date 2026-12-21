// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::hash::Hash;

use beamshift_contracts::{HarnessId, ManagerConversationSettingsDto, ProjectRecord, TabSummary};
use leptos::prelude::*;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use web_sys::Storage;

use crate::chat_role::ChatSurfaceRole;
use crate::url_state::{Stage, UrlState};

const PROJECT_UI_KEY_PREFIX: &str = "beamshift:project-ui:";
const MANAGER_MODEL_PREFS_KEY: &str = "beamshift:manager-model-prefs";
const MANAGER_RAIL_MODE_KEY: &str = "beamshift:manager-rail-mode";
const MAX_RECENT_MODELS: usize = 5;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SessionsMode {
    #[default]
    Chat,
    Terminal,
}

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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum StoredStage {
    #[default]
    Manager,
    Board,
    Sessions,
    Terminal,
    Supervision,
}

impl StoredStage {
    const fn into_stage(self) -> Stage {
        match self {
            Self::Manager => Stage::Manager,
            Self::Board => Stage::Board,
            Self::Sessions | Self::Terminal => Stage::Sessions,
            Self::Supervision => Stage::Supervision,
        }
    }
}

#[derive(Deserialize)]
struct StoredProjectUiState {
    #[serde(default, deserialize_with = "default_when_malformed")]
    stage: StoredStage,
    #[serde(default, deserialize_with = "optional_when_malformed")]
    sessions_mode: Option<SessionsMode>,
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
    #[serde(default, deserialize_with = "default_when_malformed")]
    session_conversation_id: Option<i64>,
    #[serde(default, deserialize_with = "default_when_malformed")]
    session_new_chat: bool,
    #[serde(default, deserialize_with = "default_when_malformed")]
    session_selection: Option<ManagerConversationSettingsDto>,
}

impl From<StoredProjectUiState> for ProjectUiState {
    fn from(raw: StoredProjectUiState) -> Self {
        let sessions_mode = raw.sessions_mode.unwrap_or(match raw.stage {
            StoredStage::Terminal => SessionsMode::Terminal,
            StoredStage::Manager
            | StoredStage::Board
            | StoredStage::Sessions
            | StoredStage::Supervision => SessionsMode::Chat,
        });
        Self {
            stage: raw.stage.into_stage(),
            sessions_mode,
            last_tab_id: raw.last_tab_id,
            last_vm_id: raw.last_vm_id,
            open_vm_ids: raw.open_vm_ids,
            manager_conversation_id: raw.manager_conversation_id,
            manager_new_chat: raw.manager_new_chat,
            manager_selection: raw.manager_selection,
            session_conversation_id: raw.session_conversation_id,
            session_new_chat: raw.session_new_chat,
            session_selection: raw.session_selection,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "StoredProjectUiState")]
pub struct ProjectUiState {
    stage: Stage,
    sessions_mode: SessionsMode,
    last_tab_id: Option<String>,
    last_vm_id: Option<String>,
    open_vm_ids: Vec<String>,
    manager_conversation_id: Option<i64>,
    manager_new_chat: bool,
    manager_selection: Option<ManagerConversationSettingsDto>,
    session_conversation_id: Option<i64>,
    session_new_chat: bool,
    session_selection: Option<ManagerConversationSettingsDto>,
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

    pub const fn sessions_mode(&self) -> SessionsMode {
        self.sessions_mode
    }

    pub const fn set_sessions_mode(&mut self, mode: SessionsMode) {
        self.sessions_mode = mode;
    }

    pub fn last_vm_id(&self) -> Option<&str> {
        self.last_vm_id.as_deref()
    }

    pub fn open_vm_ids(&self) -> &[String] {
        &self.open_vm_ids
    }

    pub const fn chat_target(&self, role: ChatSurfaceRole) -> PersistedManagerTarget {
        let (new_chat, conversation_id) = match role {
            ChatSurfaceRole::Manager => (self.manager_new_chat, self.manager_conversation_id),
            ChatSurfaceRole::CodingSession => (self.session_new_chat, self.session_conversation_id),
        };
        if new_chat {
            PersistedManagerTarget::NewChat
        } else if let Some(cid) = conversation_id {
            PersistedManagerTarget::Selected(cid)
        } else {
            PersistedManagerTarget::Latest
        }
    }

    pub const fn chat_conversation_id(&self, role: ChatSurfaceRole) -> Option<i64> {
        match role {
            ChatSurfaceRole::Manager => self.manager_conversation_id,
            ChatSurfaceRole::CodingSession => self.session_conversation_id,
        }
    }

    pub const fn set_chat_conversation_id(
        &mut self,
        role: ChatSurfaceRole,
        conversation_id: Option<i64>,
    ) {
        match role {
            ChatSurfaceRole::Manager => {
                self.manager_conversation_id = conversation_id;
                self.manager_new_chat = false;
            }
            ChatSurfaceRole::CodingSession => {
                self.session_conversation_id = conversation_id;
                self.session_new_chat = false;
            }
        }
    }

    pub const fn set_chat_new_chat(&mut self, role: ChatSurfaceRole) {
        match role {
            ChatSurfaceRole::Manager => {
                self.manager_conversation_id = None;
                self.manager_new_chat = true;
            }
            ChatSurfaceRole::CodingSession => {
                self.session_conversation_id = None;
                self.session_new_chat = true;
            }
        }
    }

    pub const fn chat_selection(
        &self,
        role: ChatSurfaceRole,
    ) -> Option<&ManagerConversationSettingsDto> {
        match role {
            ChatSurfaceRole::Manager => self.manager_selection.as_ref(),
            ChatSurfaceRole::CodingSession => self.session_selection.as_ref(),
        }
    }

    pub fn set_chat_selection(
        &mut self,
        role: ChatSurfaceRole,
        selection: ManagerConversationSettingsDto,
    ) {
        if selection.model.trim().is_empty() {
            return;
        }
        match role {
            ChatSurfaceRole::Manager => self.manager_selection = Some(selection),
            ChatSurfaceRole::CodingSession => self.session_selection = Some(selection),
        }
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

    let stage_tracking = Effect::new(move |_| {
        let Some(project_id) = active_project_id.get() else {
            return;
        };
        let (stage, next_sessions_mode) = url_state.with(|state| {
            let mode = if state.is_headless_chat_mode() {
                Some(SessionsMode::Chat)
            } else if state.is_terminal_mode() {
                Some(SessionsMode::Terminal)
            } else {
                None
            };
            (state.stage(), mode)
        });
        ProjectUiState::update(&project_id, |state| {
            state.stage = stage;
            if let Some(mode) = next_sessions_mode {
                state.set_sessions_mode(mode);
            }
        });
    });

    let active_tab_tracking = Effect::new(move |_| {
        let Some(project_id) = active_project_id.get() else {
            return;
        };
        let Some(tab_id) = url_state.with(|state| {
            state
                .is_terminal_mode()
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

    let open_vm_tracking = Effect::new(move |_| {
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

    on_cleanup(move || {
        stage_tracking.stop();
        active_tab_tracking.stop();
        open_vm_tracking.stop();
    });
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ChatDraftKey {
    pub role: ChatSurfaceRole,
    pub project_id: String,
    pub conversation_id: Option<i64>,
}

impl ChatDraftKey {
    #[must_use]
    pub fn new(
        role: ChatSurfaceRole,
        project_id: impl Into<String>,
        conversation_id: Option<i64>,
    ) -> Self {
        Self {
            role,
            project_id: project_id.into(),
            conversation_id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedStagedAttachment {
    pub scope_id: String,
    pub server_id: String,
    pub file_name: String,
    pub server_name: String,
    pub size_bytes: u64,
    pub is_image: bool,
}

impl PersistedStagedAttachment {
    #[must_use]
    pub fn is_valid(&self) -> bool {
        !self.scope_id.is_empty() && !self.server_id.is_empty()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatDraftExtras {
    #[serde(default, deserialize_with = "default_when_malformed")]
    pub quotes: Vec<String>,
    #[serde(default, deserialize_with = "default_when_malformed")]
    pub attachments: Vec<PersistedStagedAttachment>,
}

impl ChatDraftExtras {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.quotes.is_empty() && self.attachments.is_empty()
    }

    fn normalize(&mut self) {
        let mut seen_quotes = HashSet::new();
        self.quotes
            .retain(|quote| !quote.is_empty() && seen_quotes.insert(quote.clone()));
        let mut seen_attachments = HashSet::new();
        self.attachments.retain(|item| {
            item.is_valid()
                && seen_attachments.insert((item.scope_id.clone(), item.server_id.clone()))
        });
    }
}

#[must_use]
pub fn decode_chat_draft_extras(raw: &str) -> ChatDraftExtras {
    let mut extras: ChatDraftExtras = serde_json::from_str(raw).unwrap_or_else(|error| {
        leptos::logging::warn!("discarding unreadable chat draft extras: {error}");
        ChatDraftExtras::default()
    });
    extras.normalize();
    extras
}

#[must_use]
pub fn encode_chat_draft_extras(extras: &ChatDraftExtras) -> Option<String> {
    let mut normalized = extras.clone();
    normalized.normalize();
    if normalized.is_empty() {
        return None;
    }
    match serde_json::to_string(&normalized) {
        Ok(encoded) => Some(encoded),
        Err(error) => {
            leptos::logging::warn!("could not encode chat draft extras: {error}");
            None
        }
    }
}

pub fn load_chat_draft_extras(
    role: ChatSurfaceRole,
    project_id: &str,
    conversation_id: Option<i64>,
) -> ChatDraftExtras {
    if project_id.is_empty() {
        return ChatDraftExtras::default();
    }
    local_storage()
        .and_then(|storage| {
            storage
                .get_item(&chat_draft_extras_key(role, project_id, conversation_id))
                .ok()
                .flatten()
        })
        .map_or_else(ChatDraftExtras::default, |raw| {
            decode_chat_draft_extras(&raw)
        })
}

pub fn save_chat_draft_extras(
    role: ChatSurfaceRole,
    project_id: &str,
    conversation_id: Option<i64>,
    extras: &ChatDraftExtras,
) {
    if project_id.is_empty() {
        return;
    }
    let Some(storage) = local_storage() else {
        return;
    };
    let key = chat_draft_extras_key(role, project_id, conversation_id);
    let outcome = match encode_chat_draft_extras(extras) {
        Some(encoded) => storage.set_item(&key, &encoded),
        None => storage.remove_item(&key),
    };
    if let Err(error) = outcome {
        leptos::logging::warn!("could not update chat draft extras: {error:?}");
    }
}

pub fn update_chat_draft_extras(
    role: ChatSurfaceRole,
    project_id: &str,
    conversation_id: Option<i64>,
    change: impl FnOnce(&mut ChatDraftExtras),
) {
    if project_id.is_empty() {
        return;
    }
    let mut extras = load_chat_draft_extras(role, project_id, conversation_id);
    change(&mut extras);
    save_chat_draft_extras(role, project_id, conversation_id, &extras);
}

pub fn clear_chat_draft(role: ChatSurfaceRole, project_id: &str, conversation_id: Option<i64>) {
    save_chat_draft(role, project_id, conversation_id, "");
    save_chat_draft_extras(
        role,
        project_id,
        conversation_id,
        &ChatDraftExtras::default(),
    );
}

pub fn load_chat_draft(
    role: ChatSurfaceRole,
    project_id: &str,
    conversation_id: Option<i64>,
) -> String {
    if project_id.is_empty() {
        return String::new();
    }
    local_storage()
        .and_then(|storage| {
            storage
                .get_item(&chat_draft_key(role, project_id, conversation_id))
                .ok()
                .flatten()
        })
        .unwrap_or_default()
}

pub fn save_chat_draft(
    role: ChatSurfaceRole,
    project_id: &str,
    conversation_id: Option<i64>,
    text: &str,
) {
    if project_id.is_empty() {
        return;
    }
    let Some(storage) = local_storage() else {
        return;
    };
    let key = chat_draft_key(role, project_id, conversation_id);
    let outcome = if text.is_empty() {
        storage.remove_item(&key)
    } else {
        storage.set_item(&key, text)
    };
    if let Err(error) = outcome {
        leptos::logging::warn!("could not update chat draft: {error:?}");
    }
}

pub(crate) fn chat_draft_key(
    role: ChatSurfaceRole,
    project_id: &str,
    conversation_id: Option<i64>,
) -> String {
    let prefix = role.draft_key_prefix();
    match conversation_id {
        Some(id) => format!("{prefix}{project_id}:{id}"),
        None => format!("{prefix}{project_id}:new"),
    }
}

pub(crate) fn chat_draft_extras_key(
    role: ChatSurfaceRole,
    project_id: &str,
    conversation_id: Option<i64>,
) -> String {
    format!(
        "{}:extras",
        chat_draft_key(role, project_id, conversation_id)
    )
}

fn storage_key(project_id: &str) -> String {
    format!("{PROJECT_UI_KEY_PREFIX}{project_id}")
}

fn local_storage() -> Option<Storage> {
    web_sys::window().and_then(|window| window.local_storage().ok().flatten())
}

fn optional_when_malformed<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let raw = serde_json::Value::deserialize(deserializer)?;
    if raw.is_null() {
        return Ok(None);
    }
    Ok(serde_json::from_value(raw).map_or_else(
        |error| {
            leptos::logging::warn!("ignoring unreadable stored field: {error}");
            None
        },
        Some,
    ))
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

    use super::{
        ChatDraftExtras, PersistedManagerTarget, PersistedStagedAttachment, ProjectUiState,
        SessionsMode, chat_draft_extras_key, chat_draft_key, decode_chat_draft_extras,
        encode_chat_draft_extras,
    };
    use crate::chat_role::ChatSurfaceRole;
    use crate::url_state::Stage;

    #[test]
    fn project_ui_state_round_trips_new_chat_and_selected_targets_independently()
    -> Result<(), serde_json::Error> {
        let mut state = ProjectUiState::default();
        assert_eq!(
            state.chat_target(ChatSurfaceRole::Manager),
            PersistedManagerTarget::Latest
        );
        assert_eq!(
            state.chat_target(ChatSurfaceRole::CodingSession),
            PersistedManagerTarget::Latest
        );

        state.set_chat_new_chat(ChatSurfaceRole::Manager);
        state.set_chat_conversation_id(ChatSurfaceRole::CodingSession, Some(91));
        assert_eq!(
            state.chat_target(ChatSurfaceRole::Manager),
            PersistedManagerTarget::NewChat
        );
        assert_eq!(
            state.chat_target(ChatSurfaceRole::CodingSession),
            PersistedManagerTarget::Selected(91)
        );
        let encoded_new = serde_json::to_string(&state)?;
        let decoded_new: ProjectUiState = serde_json::from_str(&encoded_new)?;
        assert_eq!(
            decoded_new.chat_target(ChatSurfaceRole::Manager),
            PersistedManagerTarget::NewChat
        );
        assert_eq!(
            decoded_new.chat_target(ChatSurfaceRole::CodingSession),
            PersistedManagerTarget::Selected(91)
        );

        state.set_chat_conversation_id(ChatSurfaceRole::Manager, Some(42));
        state.set_chat_new_chat(ChatSurfaceRole::CodingSession);
        let encoded_selected = serde_json::to_string(&state)?;
        let decoded_selected: ProjectUiState = serde_json::from_str(&encoded_selected)?;
        assert_eq!(
            decoded_selected.chat_target(ChatSurfaceRole::Manager),
            PersistedManagerTarget::Selected(42)
        );
        assert_eq!(
            decoded_selected.chat_target(ChatSurfaceRole::CodingSession),
            PersistedManagerTarget::NewChat
        );

        state.set_chat_conversation_id(ChatSurfaceRole::Manager, None);
        state.set_chat_conversation_id(ChatSurfaceRole::CodingSession, None);
        assert_eq!(
            state.chat_target(ChatSurfaceRole::Manager),
            PersistedManagerTarget::Latest
        );
        assert_eq!(
            state.chat_target(ChatSurfaceRole::CodingSession),
            PersistedManagerTarget::Latest
        );
        Ok(())
    }

    #[test]
    fn chat_draft_keys_are_namespaced_by_role() {
        assert_ne!(
            chat_draft_key(ChatSurfaceRole::Manager, "proj-1", None),
            chat_draft_key(ChatSurfaceRole::CodingSession, "proj-1", None)
        );
        assert_ne!(
            chat_draft_key(ChatSurfaceRole::Manager, "proj-1", Some(7)),
            chat_draft_key(ChatSurfaceRole::CodingSession, "proj-1", Some(7))
        );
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
    fn project_ui_state_round_trips_role_selections_and_recovers_malformed_json()
    -> Result<(), SelectionTestError> {
        let cc = HarnessId::parse("cc")?;
        let pi = HarnessId::parse("pi")?;
        let mut state = ProjectUiState::default();
        assert_eq!(state.chat_selection(ChatSurfaceRole::Manager), None);
        assert_eq!(state.chat_selection(ChatSurfaceRole::CodingSession), None);

        state.set_chat_selection(
            ChatSurfaceRole::Manager,
            ManagerConversationSettingsDto {
                harness: cc.clone(),
                model: String::from("   "),
                reasoning_effort: ReasoningEffortLevel::High,
            },
        );
        assert_eq!(state.chat_selection(ChatSurfaceRole::Manager), None);

        let manager_selection = ManagerConversationSettingsDto {
            harness: cc,
            model: String::from("deepseek/deepseek-v4.1-flash-1214"),
            reasoning_effort: ReasoningEffortLevel::XHigh,
        };
        let session_selection = ManagerConversationSettingsDto {
            harness: pi,
            model: String::from("pi-coder"),
            reasoning_effort: ReasoningEffortLevel::Medium,
        };
        state.set_chat_selection(ChatSurfaceRole::Manager, manager_selection.clone());
        state.set_chat_selection(ChatSurfaceRole::CodingSession, session_selection.clone());
        let encoded = serde_json::to_string(&state)?;
        let decoded: ProjectUiState = serde_json::from_str(&encoded)?;
        assert_eq!(
            decoded.chat_selection(ChatSurfaceRole::Manager),
            Some(&manager_selection)
        );
        assert_eq!(
            decoded.chat_selection(ChatSurfaceRole::CodingSession),
            Some(&session_selection)
        );

        let malformed = r#"{"stage":"manager","manager_conversation_id":11,"manager_selection":{"harness":"","model":123}}"#;
        let parsed: ProjectUiState = serde_json::from_str(malformed)?;
        assert_eq!(
            parsed.chat_target(ChatSurfaceRole::Manager),
            PersistedManagerTarget::Selected(11)
        );
        assert_eq!(parsed.chat_selection(ChatSurfaceRole::Manager), None);
        Ok(())
    }

    #[test]
    fn project_ui_state_deserializes_legacy_terminal_stage_and_persists_sessions_mode()
    -> Result<(), serde_json::Error> {
        let legacy_terminal = r#"{"stage":"terminal","last_tab_id":"tab-7"}"#;
        let parsed_terminal: ProjectUiState = serde_json::from_str(legacy_terminal)?;
        assert_eq!(parsed_terminal.stage(), Stage::Sessions);
        assert_eq!(parsed_terminal.sessions_mode(), SessionsMode::Terminal);

        let sessions_without_mode = r#"{"stage":"sessions"}"#;
        let parsed_sessions: ProjectUiState = serde_json::from_str(sessions_without_mode)?;
        assert_eq!(parsed_sessions.stage(), Stage::Sessions);
        assert_eq!(parsed_sessions.sessions_mode(), SessionsMode::Chat);

        let fresh_empty: ProjectUiState = serde_json::from_str("{}")?;
        assert_eq!(fresh_empty.stage(), Stage::Manager);
        assert_eq!(fresh_empty.sessions_mode(), SessionsMode::Chat);

        let explicit_chat_override = r#"{"stage":"terminal","sessions_mode":"chat"}"#;
        let parsed_override: ProjectUiState = serde_json::from_str(explicit_chat_override)?;
        assert_eq!(parsed_override.stage(), Stage::Sessions);
        assert_eq!(parsed_override.sessions_mode(), SessionsMode::Chat);

        let mut persisted = parsed_sessions;
        persisted.set_sessions_mode(SessionsMode::Terminal);
        let encoded = serde_json::to_string(&persisted)?;
        let decoded: ProjectUiState = serde_json::from_str(&encoded)?;
        assert_eq!(decoded.stage(), Stage::Sessions);
        assert_eq!(decoded.sessions_mode(), SessionsMode::Terminal);

        let legacy_selected = r#"{"stage":"manager","manager_conversation_id":17}"#;
        let parsed_selected: ProjectUiState = serde_json::from_str(legacy_selected)?;
        assert_eq!(
            parsed_selected.chat_target(ChatSurfaceRole::Manager),
            PersistedManagerTarget::Selected(17)
        );

        let legacy_empty = r#"{"stage":"board"}"#;
        let parsed_empty: ProjectUiState = serde_json::from_str(legacy_empty)?;
        assert_eq!(
            parsed_empty.chat_target(ChatSurfaceRole::Manager),
            PersistedManagerTarget::Latest
        );

        let malformed_flag =
            r#"{"stage":"manager","manager_conversation_id":9,"manager_new_chat":"nope"}"#;
        let parsed_malformed: ProjectUiState = serde_json::from_str(malformed_flag)?;
        assert_eq!(
            parsed_malformed.chat_target(ChatSurfaceRole::Manager),
            PersistedManagerTarget::Selected(9)
        );
        Ok(())
    }

    #[test]
    fn chat_draft_extras_keys_are_distinct_from_text_keys_and_scoped_by_role_and_chat() {
        let text_new = chat_draft_key(ChatSurfaceRole::Manager, "proj-1", None);
        let extras_new = chat_draft_extras_key(ChatSurfaceRole::Manager, "proj-1", None);
        let extras_conv = chat_draft_extras_key(ChatSurfaceRole::Manager, "proj-1", Some(4));
        let extras_session =
            chat_draft_extras_key(ChatSurfaceRole::CodingSession, "proj-1", Some(4));
        assert_ne!(text_new, extras_new);
        assert_ne!(extras_new, extras_conv);
        assert_ne!(extras_conv, extras_session);
    }

    #[test]
    fn chat_draft_extras_round_trip_cleans_up_empty_and_sanitizes_malformed_entries() {
        assert_eq!(encode_chat_draft_extras(&ChatDraftExtras::default()), None);

        let extras = ChatDraftExtras {
            quotes: vec![
                String::from("first quote"),
                String::new(),
                String::from("first quote"),
                String::from("second quote"),
            ],
            attachments: vec![
                PersistedStagedAttachment {
                    scope_id: String::from("proj-1"),
                    server_id: String::from("att-1"),
                    file_name: String::from("photo.png"),
                    server_name: String::from("photo.png"),
                    size_bytes: 2048,
                    is_image: true,
                },
                PersistedStagedAttachment {
                    scope_id: String::from("proj-1"),
                    server_id: String::from("att-1"),
                    file_name: String::from("duplicate.png"),
                    server_name: String::from("duplicate.png"),
                    size_bytes: 2048,
                    is_image: true,
                },
                PersistedStagedAttachment {
                    scope_id: String::new(),
                    server_id: String::from("bad"),
                    file_name: String::from("bad.png"),
                    server_name: String::from("bad.png"),
                    size_bytes: 10,
                    is_image: true,
                },
            ],
        };

        let encoded = encode_chat_draft_extras(&extras);
        assert!(encoded.is_some());
        if let Some(json) = encoded {
            let decoded = decode_chat_draft_extras(&json);
            assert_eq!(decoded.quotes, vec!["first quote", "second quote"]);
            assert_eq!(decoded.attachments.len(), 1);
            assert_eq!(decoded.attachments[0].server_id, "att-1");
            assert!(decoded.attachments[0].is_image);
        }

        let only_invalid = ChatDraftExtras {
            quotes: vec![String::new()],
            attachments: vec![PersistedStagedAttachment {
                scope_id: String::from("proj-1"),
                server_id: String::new(),
                file_name: String::from("bad.png"),
                server_name: String::from("bad.png"),
                size_bytes: 10,
                is_image: true,
            }],
        };
        assert_eq!(encode_chat_draft_extras(&only_invalid), None);

        assert_eq!(
            decode_chat_draft_extras("{not-json"),
            ChatDraftExtras::default()
        );
        assert_eq!(
            decode_chat_draft_extras(r#"{"quotes":123,"attachments":"nope"}"#),
            ChatDraftExtras::default()
        );
    }
}
