// SPDX-License-Identifier: AGPL-3.0-only

use wasm_bindgen::JsValue;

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
pub struct UrlState {
    pub project: Option<String>,
    pub stage: Stage,
    pub tab: Option<String>,
    pub view: SheetView,
    pub edit_project: Option<String>,
    pub board_item: Option<BoardItem>,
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
            ["p", encoded_project, rest @ ..] => {
                let project = decode_segment(encoded_project);
                match rest {
                    ["board", item @ ..] => Self {
                        project,
                        stage: Stage::Board,
                        board_item: parse_board_item(item),
                        ..Self::empty()
                    },
                    ["supervision"] => Self {
                        project,
                        stage: Stage::Supervision,
                        ..Self::empty()
                    },
                    ["terminal"] => Self {
                        project,
                        stage: Stage::Terminal,
                        ..Self::empty()
                    },
                    ["terminal", encoded_tab] => Self {
                        project,
                        stage: Stage::Terminal,
                        tab: decode_segment(encoded_tab),
                        ..Self::empty()
                    },
                    _ => Self {
                        project,
                        stage: Stage::Manager,
                        ..Self::empty()
                    },
                }
            }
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
        let Some(project) = self.project.as_deref().filter(|value| !value.is_empty()) else {
            return String::from("/");
        };
        let encoded_project = encode_segment(project);
        match self.stage {
            Stage::Manager => format!("/p/{encoded_project}"),
            Stage::Board => match self.board_item {
                Some(BoardItem::Task(id)) => format!("/p/{encoded_project}/board/task/{id}"),
                Some(BoardItem::Milestone(id)) => {
                    format!("/p/{encoded_project}/board/milestone/{id}")
                }
                None => format!("/p/{encoded_project}/board"),
            },
            Stage::Supervision => format!("/p/{encoded_project}/supervision"),
            Stage::Terminal => match self.tab.as_deref().filter(|value| !value.is_empty()) {
                Some(tab_id) => {
                    let encoded_tab = encode_segment(tab_id);
                    format!("/p/{encoded_project}/terminal/{encoded_tab}")
                }
                None => format!("/p/{encoded_project}/terminal"),
            },
        }
    }

    pub fn enter_stage(&mut self, stage: Stage) {
        self.stage = stage;
        if stage != Stage::Board {
            self.board_item = None;
        }
    }

    pub fn switch_project(&mut self, project: Option<String>) {
        self.project = project;
        self.board_item = None;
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
            project: None,
            stage: Stage::Manager,
            tab: None,
            view: SheetView::None,
            edit_project: None,
            board_item: None,
        }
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
