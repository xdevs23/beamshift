// SPDX-License-Identifier: AGPL-3.0-only

use std::iter;

use beamshift_contracts::ProjectRecord;
use wasm_bindgen::JsValue;

const RECENT_PROJECTS_KEY: &str = "beamshift:recent-projects";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Manager,
    Board,
    Terminal,
    Supervision,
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
        tab: Option<String>,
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
            tab: None,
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
                tab,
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
                    Stage::Terminal => match tab {
                        Some(tab_id) => {
                            format!("/p/{encoded_project}/terminal/{}", encode_segment(tab_id))
                        }
                        None => format!("/p/{encoded_project}/terminal"),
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
            WorkspaceTarget::Scratch { .. } => Stage::Terminal,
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
            WorkspaceTarget::Project { tab, .. } => tab.as_deref(),
            WorkspaceTarget::None | WorkspaceTarget::Scratch { .. } => None,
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
        if let WorkspaceTarget::Project { tab, .. } = &mut self.target {
            *tab = tab_id;
        }
    }

    pub fn enter_project_stage(&mut self, project_id: String, next_stage: Stage) {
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
                self.target = WorkspaceTarget::project(project_id, next_stage);
            }
        }
    }

    pub fn switch_project(&mut self, project_id: Option<String>) {
        self.target = project_id.map_or(WorkspaceTarget::None, |id| {
            WorkspaceTarget::project(id, self.stage())
        });
    }

    pub fn open_project_terminal(&mut self, project_id: String, tab: Option<String>) {
        self.target = WorkspaceTarget::Project {
            id: project_id,
            stage: Stage::Terminal,
            tab,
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
            tab: None,
            board_item: parse_board_item(item),
        },
        ["supervision"] => WorkspaceTarget::project(id, Stage::Supervision),
        ["terminal"] => WorkspaceTarget::project(id, Stage::Terminal),
        ["terminal", encoded_tab] => WorkspaceTarget::Project {
            id,
            stage: Stage::Terminal,
            tab: decode_segment(encoded_tab),
            board_item: None,
        },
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
    js_sys::encode_uri_component(value)
        .as_string()
        .unwrap_or_else(|| value.to_owned())
}

fn decode_segment(raw: &str) -> Option<String> {
    let decoded = js_sys::decode_uri_component(raw)
        .ok()
        .and_then(|val| val.as_string())
        .unwrap_or_else(|| raw.to_owned());
    (!decoded.is_empty()).then_some(decoded)
}

pub fn remember_project_tab(project_id: &str, tab_id: &str) {
    if project_id.is_empty() || tab_id.is_empty() {
        return;
    }
    if let Some(window) = web_sys::window()
        && let Ok(Some(storage)) = window.session_storage()
    {
        let key = format!("beamshift:last-tab:{project_id}");
        let _saved = storage.set_item(&key, tab_id);
    }
}

#[must_use]
pub fn recall_project_tab(project_id: &str) -> Option<String> {
    if project_id.is_empty() {
        return None;
    }
    let window = web_sys::window()?;
    let storage = window.session_storage().ok()??;
    let key = format!("beamshift:last-tab:{project_id}");
    storage
        .get_item(&key)
        .ok()
        .flatten()
        .filter(|value| !value.is_empty())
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
