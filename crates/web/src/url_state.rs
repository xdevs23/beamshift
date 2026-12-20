// SPDX-License-Identifier: AGPL-3.0-only

use std::iter;

use beamshift_contracts::ProjectRecord;
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use wasm_bindgen::JsValue;

use crate::api::encode_path_segment;

const RECENT_PROJECTS_KEY: &str = "beamshift:recent-projects";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Stage {
    #[default]
    Manager,
    Board,
    #[serde(alias = "terminal")]
    Sessions,
    Supervision,
}

impl Stage {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Manager => "Manager",
            Self::Board => "Board",
            Self::Sessions => "Sessions",
            Self::Supervision => "Supervision",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionsView {
    Chat { conversation_id: Option<i64> },
    Terminal { tab: Option<String> },
}

impl Default for SessionsView {
    fn default() -> Self {
        Self::Chat {
            conversation_id: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SheetView {
    None,
    AddProject,
    EditProject,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BoardItem {
    Task(i64),
    Milestone(i64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceTarget {
    None,
    Project {
        id: String,
        stage: Stage,
        sessions_view: SessionsView,
        board_item: Option<BoardItem>,
    },
    Scratch {
        tab_id: String,
    },
}

impl WorkspaceTarget {
    const fn project(id: String, stage: Stage) -> Self {
        Self::Project {
            id,
            stage,
            sessions_view: SessionsView::Chat {
                conversation_id: None,
            },
            board_item: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrlState {
    pub target: WorkspaceTarget,
    pub view: SheetView,
    pub edit_project: Option<String>,
}

impl UrlState {
    #[must_use]
    pub fn read_current() -> Self {
        let Some(window) = web_sys::window() else {
            return Self::empty();
        };
        let pathname = window.location().pathname().unwrap_or_default();
        Self::parse_path(&pathname)
    }

    #[must_use]
    pub fn parse_path(pathname: &str) -> Self {
        let segments: Vec<&str> = pathname
            .split('/')
            .filter(|segment| !segment.is_empty())
            .collect();

        match segments.as_slice() {
            ["projects", "new"] => Self {
                view: SheetView::AddProject,
                ..Self::empty()
            },
            ["projects", encoded_id, "edit"] => Self {
                view: SheetView::EditProject,
                edit_project: decode_segment(encoded_id),
                ..Self::empty()
            },
            ["scratch", encoded_tab] => Self {
                target: decode_segment(encoded_tab).map_or(WorkspaceTarget::None, |tab_id| {
                    WorkspaceTarget::Scratch { tab_id }
                }),
                ..Self::empty()
            },
            ["p", encoded_project, rest @ ..] => Self {
                target: decode_segment(encoded_project)
                    .map_or(WorkspaceTarget::None, |id| parse_project_target(id, rest)),
                ..Self::empty()
            },
            _ => Self::empty(),
        }
    }

    #[must_use]
    pub fn to_path(&self) -> String {
        if self.view == SheetView::AddProject {
            return String::from("/projects/new");
        }
        if self.view == SheetView::EditProject
            && let Some(edit_id) = self
                .edit_project
                .as_deref()
                .filter(|value| !value.is_empty())
        {
            let encoded = encode_segment(edit_id);
            return format!("/projects/{encoded}/edit");
        }
        match &self.target {
            WorkspaceTarget::None => String::from("/"),
            WorkspaceTarget::Scratch { tab_id } => format!("/scratch/{}", encode_segment(tab_id)),
            WorkspaceTarget::Project {
                id,
                stage,
                sessions_view,
                board_item,
            } => {
                let encoded_project = encode_segment(id);
                match stage {
                    Stage::Manager => format!("/p/{encoded_project}"),
                    Stage::Board => match board_item {
                        Some(BoardItem::Task(item_id)) => {
                            format!("/p/{encoded_project}/board/task/{item_id}")
                        }
                        Some(BoardItem::Milestone(item_id)) => {
                            format!("/p/{encoded_project}/board/milestone/{item_id}")
                        }
                        None => format!("/p/{encoded_project}/board"),
                    },
                    Stage::Supervision => format!("/p/{encoded_project}/supervision"),
                    Stage::Sessions => match sessions_view {
                        SessionsView::Chat {
                            conversation_id: Some(cid),
                        } => format!("/p/{encoded_project}/sessions/chat/{cid}"),
                        SessionsView::Chat {
                            conversation_id: None,
                        } => format!("/p/{encoded_project}/sessions"),
                        SessionsView::Terminal { tab: Some(tab_id) } => {
                            format!(
                                "/p/{encoded_project}/sessions/terminal/{}",
                                encode_segment(tab_id)
                            )
                        }
                        SessionsView::Terminal { tab: None } => {
                            format!("/p/{encoded_project}/sessions/terminal")
                        }
                    },
                }
            }
        }
    }

    #[must_use]
    pub const fn stage(&self) -> Stage {
        match &self.target {
            WorkspaceTarget::None => Stage::Manager,
            WorkspaceTarget::Project { stage, .. } => *stage,
            WorkspaceTarget::Scratch { .. } => Stage::Sessions,
        }
    }

    #[must_use]
    pub const fn is_terminal_mode(&self) -> bool {
        matches!(
            &self.target,
            WorkspaceTarget::Scratch { .. }
                | WorkspaceTarget::Project {
                    stage: Stage::Sessions,
                    sessions_view: SessionsView::Terminal { .. },
                    ..
                }
        )
    }

    #[must_use]
    pub const fn is_headless_chat_mode(&self) -> bool {
        matches!(
            &self.target,
            WorkspaceTarget::Project {
                stage: Stage::Sessions,
                sessions_view: SessionsView::Chat { .. },
                ..
            }
        )
    }

    #[must_use]
    pub const fn sessions_chat_conversation_id(&self) -> Option<i64> {
        match &self.target {
            WorkspaceTarget::Project {
                stage: Stage::Sessions,
                sessions_view: SessionsView::Chat { conversation_id },
                ..
            } => *conversation_id,
            WorkspaceTarget::None
            | WorkspaceTarget::Project { .. }
            | WorkspaceTarget::Scratch { .. } => None,
        }
    }

    pub const fn set_sessions_chat_conversation_id(&mut self, next_id: Option<i64>) {
        if let WorkspaceTarget::Project {
            stage: Stage::Sessions,
            sessions_view: SessionsView::Chat { conversation_id },
            ..
        } = &mut self.target
        {
            *conversation_id = next_id;
        }
    }

    #[must_use]
    pub fn project_id(&self) -> Option<&str> {
        match &self.target {
            WorkspaceTarget::Project { id, .. } => Some(id),
            WorkspaceTarget::None | WorkspaceTarget::Scratch { .. } => None,
        }
    }

    #[must_use]
    pub fn project_tab(&self) -> Option<&str> {
        match &self.target {
            WorkspaceTarget::Project {
                sessions_view: SessionsView::Terminal { tab },
                ..
            } => tab.as_deref(),
            WorkspaceTarget::None
            | WorkspaceTarget::Project { .. }
            | WorkspaceTarget::Scratch { .. } => None,
        }
    }

    #[must_use]
    pub fn scratch_tab(&self) -> Option<&str> {
        match &self.target {
            WorkspaceTarget::Scratch { tab_id } => Some(tab_id),
            WorkspaceTarget::None | WorkspaceTarget::Project { .. } => None,
        }
    }

    #[must_use]
    pub const fn board_item(&self) -> Option<BoardItem> {
        match &self.target {
            WorkspaceTarget::Project { board_item, .. } => *board_item,
            WorkspaceTarget::None | WorkspaceTarget::Scratch { .. } => None,
        }
    }

    pub const fn set_board_item(&mut self, item: Option<BoardItem>) {
        if let WorkspaceTarget::Project { board_item, .. } = &mut self.target {
            *board_item = item;
        }
    }

    pub fn set_project_tab(&mut self, tab_id: Option<String>) {
        if let WorkspaceTarget::Project {
            stage,
            sessions_view,
            board_item,
            ..
        } = &mut self.target
        {
            match tab_id {
                Some(tab) => {
                    *stage = Stage::Sessions;
                    *sessions_view = SessionsView::Terminal { tab: Some(tab) };
                    *board_item = None;
                }
                None => {
                    if let SessionsView::Terminal { tab } = sessions_view {
                        *tab = None;
                    }
                }
            }
        }
    }

    pub fn enter_project_stage(&mut self, project_id: String, next_stage: Stage) {
        let preserve_terminal = self.is_terminal_mode();
        match &mut self.target {
            WorkspaceTarget::Project {
                id,
                stage,
                board_item,
                ..
            } if *id == project_id => {
                *stage = next_stage;
                if next_stage != Stage::Board {
                    *board_item = None;
                }
            }
            WorkspaceTarget::None
            | WorkspaceTarget::Project { .. }
            | WorkspaceTarget::Scratch { .. } => {
                let sessions_view = if preserve_terminal {
                    SessionsView::Terminal { tab: None }
                } else {
                    SessionsView::default()
                };
                self.target = WorkspaceTarget::Project {
                    id: project_id,
                    stage: next_stage,
                    sessions_view,
                    board_item: None,
                };
            }
        }
    }

    pub fn switch_project(&mut self, project_id: Option<String>) {
        let stage = self.stage();
        let sessions_view = if self.is_terminal_mode() {
            SessionsView::Terminal { tab: None }
        } else {
            SessionsView::default()
        };
        self.target = project_id.map_or(WorkspaceTarget::None, |id| WorkspaceTarget::Project {
            id,
            stage,
            sessions_view,
            board_item: None,
        });
    }

    pub fn open_project_headless_chat(&mut self, project_id: String, conversation_id: Option<i64>) {
        self.target = WorkspaceTarget::Project {
            id: project_id,
            stage: Stage::Sessions,
            sessions_view: SessionsView::Chat { conversation_id },
            board_item: None,
        };
    }

    pub fn open_project_terminal(&mut self, project_id: String, tab: Option<String>) {
        self.target = WorkspaceTarget::Project {
            id: project_id,
            stage: Stage::Sessions,
            sessions_view: SessionsView::Terminal { tab },
            board_item: None,
        };
    }

    pub fn open_scratch_terminal(&mut self, tab_id: String) {
        self.target = WorkspaceTarget::Scratch { tab_id };
    }

    pub fn close_sheet(&mut self) {
        self.view = SheetView::None;
        self.edit_project = None;
    }

    pub fn write_replace(&self) {
        let Some(window) = web_sys::window() else {
            return;
        };
        let Ok(history) = window.history() else {
            return;
        };
        let next_url = self.to_path();
        let current_path = window.location().pathname().unwrap_or_default();
        let current_search = window.location().search().unwrap_or_default();
        if format!("{current_path}{current_search}") == next_url {
            return;
        }
        match history.replace_state_with_url(&JsValue::NULL, "", Some(&next_url)) {
            Ok(()) | Err(_) => {}
        }
    }

    #[must_use]
    const fn empty() -> Self {
        Self {
            target: WorkspaceTarget::None,
            view: SheetView::None,
            edit_project: None,
        }
    }
}

fn parse_project_target(id: String, rest: &[&str]) -> WorkspaceTarget {
    match rest {
        ["board", item @ ..] => WorkspaceTarget::Project {
            id,
            stage: Stage::Board,
            sessions_view: SessionsView::default(),
            board_item: parse_board_item(item),
        },
        ["supervision"] => WorkspaceTarget::project(id, Stage::Supervision),
        ["sessions"] | ["sessions", "chat"] => WorkspaceTarget::Project {
            id,
            stage: Stage::Sessions,
            sessions_view: SessionsView::Chat {
                conversation_id: None,
            },
            board_item: None,
        },
        ["sessions", "chat", raw_cid] => WorkspaceTarget::Project {
            id,
            stage: Stage::Sessions,
            sessions_view: SessionsView::Chat {
                conversation_id: raw_cid.parse().ok(),
            },
            board_item: None,
        },
        ["sessions", "terminal"] | ["terminal"] => WorkspaceTarget::Project {
            id,
            stage: Stage::Sessions,
            sessions_view: SessionsView::Terminal { tab: None },
            board_item: None,
        },
        ["sessions", "terminal", encoded_tab] | ["terminal", encoded_tab] => {
            WorkspaceTarget::Project {
                id,
                stage: Stage::Sessions,
                sessions_view: SessionsView::Terminal {
                    tab: decode_segment(encoded_tab),
                },
                board_item: None,
            }
        }
        _ => WorkspaceTarget::project(id, Stage::Manager),
    }
}

fn parse_board_item(segments: &[&str]) -> Option<BoardItem> {
    match segments {
        ["task", raw_id] => raw_id.parse().ok().map(BoardItem::Task),
        ["milestone", raw_id] => raw_id.parse().ok().map(BoardItem::Milestone),
        _ => None,
    }
}

fn encode_segment(value: &str) -> String {
    encode_path_segment(value)
}

fn decode_segment(raw: &str) -> Option<String> {
    let decoded = percent_decode_str(raw)
        .decode_utf8()
        .map_or_else(|_| raw.to_owned(), std::borrow::Cow::into_owned);
    (!decoded.is_empty()).then_some(decoded)
}

#[must_use]
pub fn recall_recent_projects() -> Vec<String> {
    web_sys::window()
        .and_then(|window| window.local_storage().ok().flatten())
        .and_then(|storage| storage.get_item(RECENT_PROJECTS_KEY).ok().flatten())
        .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
        .unwrap_or_default()
}

pub fn remember_recent_projects(project_ids: &[String]) {
    let Some(storage) = web_sys::window().and_then(|window| window.local_storage().ok().flatten())
    else {
        return;
    };
    match serde_json::to_string(project_ids) {
        Ok(encoded) => {
            if let Err(error) = storage.set_item(RECENT_PROJECTS_KEY, &encoded) {
                leptos::logging::warn!("could not store recent projects: {error:?}");
            }
        }
        Err(error) => leptos::logging::warn!("could not encode recent projects: {error}"),
    }
}

#[must_use]
pub fn promote_recent_project(recent: &[String], project_id: &str) -> Vec<String> {
    iter::once(project_id.to_owned())
        .chain(recent.iter().filter(|id| *id != project_id).cloned())
        .collect()
}

#[must_use]
pub fn order_projects_by_recent(
    projects: &[ProjectRecord],
    recent: &[String],
) -> Vec<ProjectRecord> {
    let recent_first = recent
        .iter()
        .enumerate()
        .filter(|(index, id)| !recent[..*index].contains(id))
        .filter_map(|(_, id)| projects.iter().find(|project| project.id == *id));
    let remaining = projects
        .iter()
        .filter(|project| !recent.contains(&project.id));
    recent_first.chain(remaining).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::{SessionsView, Stage, UrlState, WorkspaceTarget};

    #[test]
    fn stage_labels_and_legacy_terminal_alias() -> Result<(), serde_json::Error> {
        assert_eq!(Stage::Manager.label(), "Manager");
        assert_eq!(Stage::Board.label(), "Board");
        assert_eq!(Stage::Sessions.label(), "Sessions");
        assert_eq!(Stage::Supervision.label(), "Supervision");

        let parsed_legacy: Stage = serde_json::from_str(r#""terminal""#)?;
        assert_eq!(parsed_legacy, Stage::Sessions);
        assert_eq!(serde_json::to_string(&Stage::Sessions)?, r#""sessions""#);
        Ok(())
    }

    #[test]
    fn sessions_canonical_and_legacy_routes_parse_and_serialize() {
        let chat_default = UrlState::parse_path("/p/proj-1/sessions");
        assert_eq!(chat_default.stage(), Stage::Sessions);
        assert!(chat_default.is_headless_chat_mode());
        assert!(!chat_default.is_terminal_mode());
        assert_eq!(chat_default.sessions_chat_conversation_id(), None);
        assert_eq!(chat_default.to_path(), "/p/proj-1/sessions");

        let chat_explicit_empty = UrlState::parse_path("/p/proj-1/sessions/chat");
        assert_eq!(chat_explicit_empty, chat_default);

        let chat_selected = UrlState::parse_path("/p/proj-1/sessions/chat/42");
        assert_eq!(chat_selected.stage(), Stage::Sessions);
        assert!(chat_selected.is_headless_chat_mode());
        assert!(!chat_selected.is_terminal_mode());
        assert_eq!(chat_selected.sessions_chat_conversation_id(), Some(42));
        assert_eq!(chat_selected.to_path(), "/p/proj-1/sessions/chat/42");

        let chat_bad_id = UrlState::parse_path("/p/proj-1/sessions/chat/not-a-number");
        assert!(chat_bad_id.is_headless_chat_mode());
        assert_eq!(chat_bad_id.sessions_chat_conversation_id(), None);
        assert_eq!(chat_bad_id.to_path(), "/p/proj-1/sessions");

        let term_empty = UrlState::parse_path("/p/proj-1/sessions/terminal");
        assert_eq!(term_empty.stage(), Stage::Sessions);
        assert!(term_empty.is_terminal_mode());
        assert!(!term_empty.is_headless_chat_mode());
        assert_eq!(term_empty.project_tab(), None);
        assert_eq!(term_empty.to_path(), "/p/proj-1/sessions/terminal");

        let term_tab = UrlState::parse_path("/p/proj-1/sessions/terminal/tab%201");
        assert_eq!(term_tab.stage(), Stage::Sessions);
        assert!(term_tab.is_terminal_mode());
        assert_eq!(term_tab.project_tab(), Some("tab 1"));
        assert_eq!(term_tab.to_path(), "/p/proj-1/sessions/terminal/tab%201");

        let legacy_term_empty = UrlState::parse_path("/p/proj-1/terminal");
        assert_eq!(legacy_term_empty, term_empty);
        assert_eq!(legacy_term_empty.to_path(), "/p/proj-1/sessions/terminal");

        let legacy_term_tab = UrlState::parse_path("/p/proj-1/terminal/tab%201");
        assert_eq!(legacy_term_tab, term_tab);
        assert_eq!(
            legacy_term_tab.to_path(),
            "/p/proj-1/sessions/terminal/tab%201"
        );

        let scratch = UrlState::parse_path("/scratch/tab-9");
        assert_eq!(scratch.stage(), Stage::Sessions);
        assert!(scratch.is_terminal_mode());
        assert!(!scratch.is_headless_chat_mode());
        assert_eq!(scratch.scratch_tab(), Some("tab-9"));
        assert_eq!(scratch.to_path(), "/scratch/tab-9");
    }

    #[test]
    fn url_state_helpers_switch_between_chat_and_terminal_modes() {
        let mut state = UrlState::parse_path("/p/proj-1");
        assert_eq!(state.stage(), Stage::Manager);
        assert!(!state.is_terminal_mode());
        assert!(!state.is_headless_chat_mode());

        state.open_project_headless_chat(String::from("proj-1"), Some(7));
        assert!(state.is_headless_chat_mode());
        assert_eq!(state.sessions_chat_conversation_id(), Some(7));
        assert_eq!(state.to_path(), "/p/proj-1/sessions/chat/7");

        state.set_sessions_chat_conversation_id(None);
        assert_eq!(state.to_path(), "/p/proj-1/sessions");

        state.open_project_terminal(String::from("proj-1"), Some(String::from("t-1")));
        assert!(state.is_terminal_mode());
        assert_eq!(state.project_tab(), Some("t-1"));
        assert_eq!(state.to_path(), "/p/proj-1/sessions/terminal/t-1");
        assert!(matches!(
            state.target,
            WorkspaceTarget::Project {
                stage: Stage::Sessions,
                sessions_view: SessionsView::Terminal { .. },
                ..
            }
        ));
    }

    #[test]
    fn url_state_preserves_terminal_mode_and_updates_project_tab() {
        let mut from_terminal = UrlState::parse_path("/p/proj-1/sessions/terminal/tab-1");
        from_terminal.switch_project(Some(String::from("proj-2")));
        assert!(from_terminal.is_terminal_mode());
        assert_eq!(from_terminal.project_tab(), None);
        assert_eq!(from_terminal.to_path(), "/p/proj-2/sessions/terminal");

        let mut from_scratch = UrlState::parse_path("/scratch/tab-9");
        from_scratch.enter_project_stage(String::from("proj-2"), Stage::Sessions);
        assert!(from_scratch.is_terminal_mode());
        assert_eq!(from_scratch.project_tab(), None);
        assert_eq!(from_scratch.to_path(), "/p/proj-2/sessions/terminal");

        let mut from_chat = UrlState::parse_path("/p/proj-1/sessions/chat/4");
        from_chat.set_project_tab(None);
        assert!(from_chat.is_headless_chat_mode());
        assert_eq!(from_chat.sessions_chat_conversation_id(), Some(4));

        from_chat.set_project_tab(Some(String::from("tab-2")));
        assert!(from_chat.is_terminal_mode());
        assert_eq!(from_chat.project_tab(), Some("tab-2"));
        assert_eq!(from_chat.to_path(), "/p/proj-1/sessions/terminal/tab-2");

        from_chat.set_project_tab(None);
        assert!(from_chat.is_terminal_mode());
        assert_eq!(from_chat.project_tab(), None);
        assert_eq!(from_chat.to_path(), "/p/proj-1/sessions/terminal");
    }
}
