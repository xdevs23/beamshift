// SPDX-License-Identifier: AGPL-3.0-only

use std::str::FromStr;

use wasm_bindgen::JsValue;
use web_sys::UrlSearchParams;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SheetView {
    None,
    AddProject,
    EditProject,
    Goals,
    Ideas,
}

impl SheetView {
    #[must_use]
    pub const fn as_query_value(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::AddProject => Some("add-project"),
            Self::EditProject => Some("edit-project"),
            Self::Goals => Some("goals"),
            Self::Ideas => Some("ideas"),
        }
    }
}

impl FromStr for SheetView {
    type Err = ();

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "add-project" => Ok(Self::AddProject),
            "edit-project" => Ok(Self::EditProject),
            "goals" => Ok(Self::Goals),
            "ideas" => Ok(Self::Ideas),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrlState {
    pub project: Option<String>,
    pub tab: Option<String>,
    pub view: SheetView,
    pub edit_project: Option<String>,
    pub dir: Option<String>,
    pub show_hidden: bool,
}

impl UrlState {
    #[must_use]
    pub fn read_current() -> Self {
        let Some(window) = web_sys::window() else {
            return Self::empty();
        };
        let search = window.location().search().unwrap_or_default();
        let Ok(params) = UrlSearchParams::new_with_str(&search) else {
            return Self::empty();
        };

        let project = params.get("project").filter(|value| !value.is_empty());
        let tab = params.get("tab").filter(|value| !value.is_empty());
        let view = params
            .get("view")
            .and_then(|raw| raw.parse::<SheetView>().ok())
            .unwrap_or(SheetView::None);
        let edit_project = params.get("edit").filter(|value| !value.is_empty());
        let dir = params.get("dir").filter(|value| !value.is_empty());
        let show_hidden = matches!(params.get("hidden").as_deref(), Some("1" | "true"));

        Self {
            project,
            tab,
            view,
            edit_project,
            dir,
            show_hidden,
        }
    }

    pub fn write_replace(&self) {
        let Some(window) = web_sys::window() else {
            return;
        };
        let Ok(history) = window.history() else {
            return;
        };
        let Ok(params) = UrlSearchParams::new() else {
            return;
        };

        if let Some(project) = self.project.as_deref().filter(|value| !value.is_empty()) {
            params.set("project", project);
        }
        if let Some(tab) = self.tab.as_deref().filter(|value| !value.is_empty()) {
            params.set("tab", tab);
        }
        if let Some(view) = self.view.as_query_value() {
            params.set("view", view);
        }
        if self.view == SheetView::EditProject
            && let Some(edit) = self
                .edit_project
                .as_deref()
                .filter(|value| !value.is_empty())
        {
            params.set("edit", edit);
        }
        if matches!(self.view, SheetView::AddProject | SheetView::EditProject) {
            if let Some(dir) = self.dir.as_deref().filter(|value| !value.is_empty()) {
                params.set("dir", dir);
            }
            if self.show_hidden {
                params.set("hidden", "1");
            }
        }

        let query = params.to_string().as_string().unwrap_or_default();
        let next_url = if query.is_empty() {
            String::from("/")
        } else {
            format!("/?{query}")
        };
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
            tab: None,
            view: SheetView::None,
            edit_project: None,
            dir: None,
            show_hidden: false,
        }
    }
}
