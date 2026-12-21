// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{CreateTaskRequest, TaskStatusWire, TaskTrackWire, TaskTypeWire};

use crate::board_state::{UNTITLED_MILESTONE_LABEL, UNTITLED_TASK_LABEL, display_optional_title};
use crate::url_state::BoardItem;

pub const UNTITLED_TAB_LABEL: &str = "Untitled";
const DOCK_PILL_MAX_TITLE_CHARS: usize = 22;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SidepaneTab {
    Task {
        project_id: String,
        task_id: i64,
    },
    Milestone {
        project_id: String,
        milestone_id: i64,
    },
    CreateMilestone {
        project_id: String,
    },
}

impl SidepaneTab {
    #[must_use]
    pub fn from_board_item(project_id: impl Into<String>, item: BoardItem) -> Self {
        let project_id = project_id.into();
        match item {
            BoardItem::Task(task_id) => Self::Task {
                project_id,
                task_id,
            },
            BoardItem::Milestone(milestone_id) => Self::Milestone {
                project_id,
                milestone_id,
            },
        }
    }

    #[must_use]
    pub fn project_id(&self) -> &str {
        match self {
            Self::Task { project_id, .. }
            | Self::Milestone { project_id, .. }
            | Self::CreateMilestone { project_id } => project_id,
        }
    }

    #[must_use]
    pub const fn board_item(&self) -> Option<BoardItem> {
        match self {
            Self::Task { task_id, .. } => Some(BoardItem::Task(*task_id)),
            Self::Milestone { milestone_id, .. } => Some(BoardItem::Milestone(*milestone_id)),
            Self::CreateMilestone { .. } => None,
        }
    }

    #[must_use]
    pub fn is_cross_project(&self, active_project_id: Option<&str>) -> bool {
        active_project_id != Some(self.project_id())
    }

    #[must_use]
    pub fn fallback_key(&self) -> String {
        match self {
            Self::Task { task_id, .. } => format!("#{task_id}"),
            Self::Milestone { milestone_id, .. } => format!("M{milestone_id}"),
            Self::CreateMilestone { .. } => String::from("+M"),
        }
    }

    #[must_use]
    pub fn dom_id_suffix(&self) -> String {
        match self {
            Self::Task { task_id, .. } => format!("task-{task_id}"),
            Self::Milestone { milestone_id, .. } => format!("ms-{milestone_id}"),
            Self::CreateMilestone { project_id } => format!("new-ms-{project_id}"),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SidepaneTabsState {
    pub tabs: Vec<SidepaneTab>,
    pub active: Option<SidepaneTab>,
    pub preview_tab: Option<SidepaneTab>,
    pub open: bool,
}

impl SidepaneTabsState {
    pub fn open_preview_tab(&mut self, tab: SidepaneTab) -> Option<SidepaneTab> {
        if self.tabs.contains(&tab) {
            self.active = Some(tab);
            self.open = true;
            return None;
        }
        let replaced = if let Some(old_preview) = self.preview_tab.take() {
            if let Some(index) = self
                .tabs
                .iter()
                .position(|candidate| candidate == &old_preview)
            {
                self.tabs[index] = tab.clone();
            } else {
                self.tabs.insert(0, tab.clone());
            }
            Some(old_preview)
        } else {
            self.tabs.insert(0, tab.clone());
            None
        };
        self.preview_tab = Some(tab.clone());
        self.active = Some(tab);
        self.open = true;
        replaced
    }

    pub fn open_explicit_tab(&mut self, tab: SidepaneTab) {
        if !self.tabs.contains(&tab) {
            self.tabs.insert(0, tab.clone());
        }
        if self.preview_tab.as_ref() == Some(&tab) {
            self.preview_tab = None;
        }
        self.active = Some(tab);
        self.open = true;
    }

    pub fn promote_tab(&mut self, tab: &SidepaneTab) {
        if self.preview_tab.as_ref() == Some(tab) {
            self.preview_tab = None;
        }
    }

    #[must_use]
    pub fn should_dismiss_preview_on_navigation(&self, keep: Option<&SidepaneTab>) -> bool {
        self.preview_tab
            .as_ref()
            .is_some_and(|preview| Some(preview) != keep)
    }

    pub fn dismiss_preview_on_navigation(
        &mut self,
        keep: Option<&SidepaneTab>,
    ) -> Option<SidepaneTab> {
        if !self.should_dismiss_preview_on_navigation(keep) {
            return None;
        }
        let preview = self.preview_tab.take()?;
        self.close_tab(&preview);
        Some(preview)
    }

    pub fn select_tab(&mut self, tab: &SidepaneTab) {
        if !self.tabs.contains(tab) {
            return;
        }
        self.active = Some(tab.clone());
        self.open = true;
    }

    pub fn close_tab(&mut self, tab: &SidepaneTab) {
        if self.preview_tab.as_ref() == Some(tab) {
            self.preview_tab = None;
        }
        let Some(index) = self.tabs.iter().position(|candidate| candidate == tab) else {
            return;
        };
        self.tabs.retain(|candidate| candidate != tab);
        if self.active.as_ref() == Some(tab) {
            self.active = if self.tabs.is_empty() {
                None
            } else {
                Some(self.tabs[index.saturating_sub(1)].clone())
            };
        }
        if self.tabs.is_empty() {
            self.open = false;
        }
    }

    pub fn replace_tab(&mut self, old: &SidepaneTab, replacement: SidepaneTab) {
        if self.preview_tab.as_ref() == Some(old) || self.preview_tab.as_ref() == Some(&replacement)
        {
            self.preview_tab = None;
        }
        let was_active = self.active.as_ref() == Some(old);
        if let Some(old_index) = self.tabs.iter().position(|candidate| candidate == old) {
            if self.tabs.contains(&replacement) {
                self.tabs.retain(|candidate| candidate != old);
            } else {
                self.tabs[old_index] = replacement.clone();
            }
        } else if !self.tabs.contains(&replacement) {
            self.tabs.insert(0, replacement.clone());
        }
        if was_active {
            self.active = Some(replacement);
        }
    }

    pub fn set_open(&mut self, open: bool) {
        self.open = open;
        if self.open && self.active.is_none() {
            self.active = self.tabs.first().cloned();
        }
    }

    #[must_use]
    pub fn is_preview(&self, tab: &SidepaneTab) -> bool {
        self.preview_tab.as_ref() == Some(tab)
    }

    #[must_use]
    pub fn is_active_open(&self, tab: &SidepaneTab) -> bool {
        self.open && self.active.as_ref() == Some(tab)
    }

    #[must_use]
    pub fn contains(&self, tab: &SidepaneTab) -> bool {
        self.tabs.contains(tab)
    }

    #[must_use]
    pub const fn count(&self) -> usize {
        self.tabs.len()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabDisplay {
    pub key: String,
    pub raw_title: String,
    pub task_type: Option<TaskTypeWire>,
    pub is_milestone: bool,
    pub is_create_milestone: bool,
    pub project_name: String,
    pub cross_project: bool,
}

impl TabDisplay {
    #[must_use]
    pub fn chip_title(&self) -> (&str, bool) {
        if self.is_create_milestone {
            ("New milestone", false)
        } else {
            display_optional_title(&self.raw_title, UNTITLED_TAB_LABEL)
        }
    }

    #[must_use]
    pub fn dock_pill_label(&self) -> String {
        if self.is_create_milestone {
            String::from("New milestone")
        } else {
            format_dock_pill_label(&self.key, &self.raw_title, self.is_milestone)
        }
    }
}

#[must_use]
pub fn format_dock_pill_label(key: &str, raw_title: &str, is_milestone: bool) -> String {
    let fallback = if is_milestone {
        UNTITLED_MILESTONE_LABEL
    } else {
        UNTITLED_TASK_LABEL
    };
    let (label, _) = display_optional_title(raw_title, fallback);
    let mut chars = label.chars();
    let prefix: String = chars.by_ref().take(DOCK_PILL_MAX_TITLE_CHARS).collect();
    if chars.next().is_some() {
        format!("{key} · {prefix}…")
    } else {
        format!("{key} · {prefix}")
    }
}

#[must_use]
pub fn build_instant_create_task_request(
    milestone_id: Option<i64>,
    status: TaskStatusWire,
    task_type: Option<TaskTypeWire>,
) -> CreateTaskRequest {
    CreateTaskRequest {
        title: String::new(),
        description: String::new(),
        status: Some(status),
        track: Some(TaskTrackWire::Manual),
        task_type: Some(task_type.unwrap_or(TaskTypeWire::Todo)),
        milestone_id,
        parent_task_id: None,
    }
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{TaskStatusWire, TaskTrackWire, TaskTypeWire};

    use crate::board_state::{
        UNTITLED_MILESTONE_LABEL, UNTITLED_TASK_LABEL, display_optional_title,
    };

    use super::{
        SidepaneTab, SidepaneTabsState, UNTITLED_TAB_LABEL, build_instant_create_task_request,
        format_dock_pill_label,
    };

    fn task_tab(project: &str, id: i64) -> SidepaneTab {
        SidepaneTab::Task {
            project_id: project.to_owned(),
            task_id: id,
        }
    }

    fn ms_tab(project: &str, id: i64) -> SidepaneTab {
        SidepaneTab::Milestone {
            project_id: project.to_owned(),
            milestone_id: id,
        }
    }

    #[test]
    fn open_explicit_tab_inserts_new_at_front_and_deduplicates_existing() {
        let mut state = SidepaneTabsState::default();
        let t1 = task_tab("p1", 10);
        let t2 = task_tab("p1", 20);
        let m1 = ms_tab("p2", 3);

        state.open_explicit_tab(t1.clone());
        assert_eq!(state.tabs, vec![t1.clone()]);
        assert_eq!(state.active, Some(t1.clone()));
        assert_eq!(state.preview_tab, None);
        assert!(state.open);

        state.open_explicit_tab(t2.clone());
        assert_eq!(state.tabs, vec![t2.clone(), t1.clone()]);
        assert_eq!(state.active, Some(t2.clone()));
        assert_eq!(state.preview_tab, None);

        state.open_explicit_tab(m1.clone());
        assert_eq!(state.tabs, vec![m1.clone(), t2.clone(), t1.clone()]);
        assert_eq!(state.active, Some(m1.clone()));
        assert_eq!(state.preview_tab, None);

        state.set_open(false);
        assert!(!state.open);

        state.open_explicit_tab(t1.clone());
        assert_eq!(state.tabs, vec![m1, t2, t1.clone()]);
        assert_eq!(state.active, Some(t1));
        assert_eq!(state.preview_tab, None);
        assert!(state.open);
    }

    #[test]
    fn preview_tab_replaces_in_place_without_piling_up() {
        let mut state = SidepaneTabsState::default();
        let t1 = task_tab("p1", 10);
        let t2 = task_tab("p1", 20);
        let t3 = task_tab("p1", 30);

        assert_eq!(state.open_preview_tab(t1.clone()), None);
        assert_eq!(state.tabs, vec![t1.clone()]);
        assert_eq!(state.active, Some(t1.clone()));
        assert!(state.is_preview(&t1));
        assert!(state.open);

        assert_eq!(state.open_preview_tab(t2.clone()), Some(t1.clone()));
        assert_eq!(state.tabs, vec![t2.clone()]);
        assert_eq!(state.active, Some(t2.clone()));
        assert!(!state.is_preview(&t1));
        assert!(state.is_preview(&t2));

        assert_eq!(state.open_preview_tab(t3.clone()), Some(t2));
        assert_eq!(state.tabs, vec![t3.clone()]);
        assert_eq!(state.active, Some(t3.clone()));
        assert!(state.is_preview(&t3));
        assert_eq!(state.count(), 1);
    }

    #[test]
    fn promoting_preview_tab_keeps_it_explicit_when_opening_another_preview() {
        let mut state = SidepaneTabsState::default();
        let t1 = task_tab("p1", 10);
        let t2 = task_tab("p1", 20);
        let t3 = task_tab("p1", 30);

        assert_eq!(state.open_preview_tab(t1.clone()), None);
        assert!(state.is_preview(&t1));

        state.promote_tab(&t1);
        assert!(!state.is_preview(&t1));
        assert_eq!(state.preview_tab, None);

        assert_eq!(state.open_preview_tab(t2.clone()), None);
        assert_eq!(state.tabs, vec![t2.clone(), t1.clone()]);
        assert_eq!(state.active, Some(t2.clone()));
        assert!(!state.is_preview(&t1));
        assert!(state.is_preview(&t2));

        assert_eq!(state.open_preview_tab(t3.clone()), Some(t2));
        assert_eq!(state.tabs, vec![t3.clone(), t1.clone()]);
        assert_eq!(state.active, Some(t3.clone()));
        assert!(!state.is_preview(&t1));
        assert!(state.is_preview(&t3));
    }

    #[test]
    fn opening_existing_explicit_tab_in_preview_mode_never_downgrades_it() {
        let mut state = SidepaneTabsState::default();
        let t1 = task_tab("p1", 10);
        let t2 = task_tab("p1", 20);

        state.open_explicit_tab(t1.clone());
        assert_eq!(state.open_preview_tab(t2.clone()), None);
        assert_eq!(state.tabs, vec![t2.clone(), t1.clone()]);
        assert!(state.is_preview(&t2));

        state.set_open(false);
        assert_eq!(state.open_preview_tab(t1.clone()), None);
        assert_eq!(state.tabs, vec![t2.clone(), t1.clone()]);
        assert_eq!(state.active, Some(t1.clone()));
        assert!(!state.is_preview(&t1));
        assert!(state.is_preview(&t2));
        assert!(state.open);
    }

    #[test]
    fn open_explicit_tab_promotes_existing_preview_tab() {
        let mut state = SidepaneTabsState::default();
        let t1 = task_tab("p1", 10);

        assert_eq!(state.open_preview_tab(t1.clone()), None);
        assert!(state.is_preview(&t1));

        state.open_explicit_tab(t1.clone());
        assert_eq!(state.tabs, vec![t1.clone()]);
        assert_eq!(state.active, Some(t1.clone()));
        assert!(!state.is_preview(&t1));
        assert_eq!(state.preview_tab, None);
    }

    #[test]
    fn dismiss_preview_on_navigation_collapses_when_no_explicit_tabs_remain() {
        let mut state = SidepaneTabsState::default();
        let t1 = task_tab("p1", 10);

        assert_eq!(state.open_preview_tab(t1.clone()), None);
        assert_eq!(state.dismiss_preview_on_navigation(None), Some(t1));
        assert!(state.tabs.is_empty());
        assert_eq!(state.active, None);
        assert_eq!(state.preview_tab, None);
        assert!(!state.open);

        assert_eq!(state.dismiss_preview_on_navigation(None), None);
    }

    #[test]
    fn dismiss_preview_on_navigation_preserves_explicit_tabs_and_selects_neighbor() {
        let mut state = SidepaneTabsState::default();
        let t1 = task_tab("p1", 10);
        let t2 = task_tab("p1", 20);
        let preview = task_tab("p1", 30);

        state.open_explicit_tab(t1.clone());
        state.open_explicit_tab(t2.clone());
        assert_eq!(state.open_preview_tab(preview.clone()), None);
        assert_eq!(state.tabs, vec![preview.clone(), t2.clone(), t1.clone()]);
        assert_eq!(state.active, Some(preview.clone()));

        assert_eq!(state.dismiss_preview_on_navigation(None), Some(preview));
        assert_eq!(state.tabs, vec![t2.clone(), t1.clone()]);
        assert_eq!(state.active, Some(t2.clone()));
        assert_eq!(state.preview_tab, None);
        assert!(state.open);

        let preview2 = task_tab("p1", 40);
        assert_eq!(state.open_preview_tab(preview2.clone()), None);
        state.select_tab(&t1);
        assert_eq!(state.dismiss_preview_on_navigation(None), Some(preview2));
        assert_eq!(state.tabs, vec![t2, t1.clone()]);
        assert_eq!(state.active, Some(t1));
        assert!(state.open);
    }

    #[test]
    fn dismiss_preview_on_navigation_preserves_kept_preview_and_position() {
        let mut state = SidepaneTabsState::default();
        let t1 = task_tab("p1", 10);
        let t2 = task_tab("p1", 20);
        let preview = task_tab("p2", 30);

        state.open_explicit_tab(t1.clone());
        assert_eq!(state.open_preview_tab(preview.clone()), None);
        state.open_explicit_tab(t2.clone());
        assert_eq!(state.tabs, vec![t2.clone(), preview.clone(), t1.clone()]);
        assert_eq!(state.active, Some(t2.clone()));

        assert_eq!(state.dismiss_preview_on_navigation(Some(&preview)), None);
        assert_eq!(state.tabs, vec![t2.clone(), preview.clone(), t1.clone()]);
        assert!(state.is_preview(&preview));
        assert_eq!(state.active, Some(t2.clone()));

        assert_eq!(state.open_preview_tab(preview.clone()), None);
        assert_eq!(state.tabs, vec![t2.clone(), preview.clone(), t1.clone()]);
        assert_eq!(state.active, Some(preview.clone()));
        assert!(state.is_preview(&preview));
        assert!(state.open);

        assert_eq!(
            state.dismiss_preview_on_navigation(Some(&t2)),
            Some(preview.clone())
        );
        assert_eq!(state.tabs, vec![t2.clone(), t1]);
        assert_eq!(state.active, Some(t2));
        assert_eq!(state.preview_tab, None);
    }

    #[test]
    fn promote_tab_on_non_preview_tab_leaves_other_preview_intact() {
        let mut state = SidepaneTabsState::default();
        let explicit = task_tab("p1", 10);
        let preview = task_tab("p1", 20);
        let absent = task_tab("p1", 30);

        state.open_explicit_tab(explicit.clone());
        assert_eq!(state.open_preview_tab(preview.clone()), None);

        state.promote_tab(&explicit);
        assert!(state.is_preview(&preview));
        assert!(!state.is_preview(&explicit));

        state.promote_tab(&absent);
        assert!(state.is_preview(&preview));
    }

    #[test]
    fn replace_tab_clears_preview_when_old_or_replacement_is_preview() {
        let mut state = SidepaneTabsState::default();
        let t1 = task_tab("p1", 1);
        let old_preview = task_tab("p1", 2);
        let replacement = ms_tab("p1", 42);

        state.open_explicit_tab(t1.clone());
        assert_eq!(state.open_preview_tab(old_preview.clone()), None);
        assert!(state.is_preview(&old_preview));

        state.replace_tab(&old_preview, replacement.clone());
        assert_eq!(state.tabs, vec![replacement.clone(), t1.clone()]);
        assert_eq!(state.active, Some(replacement.clone()));
        assert_eq!(state.preview_tab, None);

        let create = SidepaneTab::CreateMilestone {
            project_id: String::from("p1"),
        };
        let target_preview = ms_tab("p1", 99);
        assert_eq!(state.open_preview_tab(target_preview.clone()), None);
        state.open_explicit_tab(create.clone());
        assert!(state.is_preview(&target_preview));

        state.replace_tab(&create, target_preview.clone());
        assert_eq!(state.tabs, vec![target_preview.clone(), replacement, t1]);
        assert_eq!(state.active, Some(target_preview));
        assert_eq!(state.preview_tab, None);
    }

    #[test]
    fn close_tab_clears_preview_tab_and_collapses_on_last_tab() {
        let mut state = SidepaneTabsState::default();
        let t1 = task_tab("p1", 1);
        let t2 = task_tab("p1", 2);
        let t3 = task_tab("p1", 3);

        state.open_explicit_tab(t1.clone());
        state.open_explicit_tab(t2.clone());
        assert_eq!(state.open_preview_tab(t3.clone()), None);
        assert_eq!(state.tabs, vec![t3.clone(), t2.clone(), t1.clone()]);
        assert!(state.is_preview(&t3));

        state.select_tab(&t2);
        state.close_tab(&t2);
        assert_eq!(state.tabs, vec![t3.clone(), t1.clone()]);
        assert_eq!(state.active, Some(t3.clone()));
        assert!(state.is_preview(&t3));
        assert!(state.open);

        state.close_tab(&t3);
        assert_eq!(state.tabs, vec![t1.clone()]);
        assert_eq!(state.active, Some(t1.clone()));
        assert_eq!(state.preview_tab, None);
        assert!(state.open);

        state.close_tab(&t1);
        assert!(state.tabs.is_empty());
        assert_eq!(state.active, None);
        assert!(!state.open);
    }

    #[test]
    fn close_inactive_tab_preserves_active_tab() {
        let mut state = SidepaneTabsState::default();
        let t1 = task_tab("p1", 1);
        let t2 = task_tab("p1", 2);
        state.open_explicit_tab(t1.clone());
        state.open_explicit_tab(t2.clone());

        state.close_tab(&t1);
        assert_eq!(state.tabs, vec![t2.clone()]);
        assert_eq!(state.active, Some(t2));
        assert!(state.open);
    }

    #[test]
    fn replace_tab_updates_in_place_deduplicates_and_tracks_active() {
        let mut state = SidepaneTabsState::default();
        let t1 = task_tab("p1", 1);
        let create = SidepaneTab::CreateMilestone {
            project_id: String::from("p1"),
        };
        let created = ms_tab("p1", 42);
        let existing = ms_tab("p1", 99);

        state.open_explicit_tab(t1.clone());
        state.open_explicit_tab(create.clone());
        assert_eq!(state.tabs, vec![create.clone(), t1.clone()]);
        assert_eq!(state.active, Some(create.clone()));

        state.replace_tab(&create, created.clone());
        assert_eq!(state.tabs, vec![created.clone(), t1.clone()]);
        assert_eq!(state.active, Some(created.clone()));

        state.open_explicit_tab(existing.clone());
        state.select_tab(&created);
        state.replace_tab(&created, existing.clone());
        assert_eq!(state.tabs, vec![existing.clone(), t1]);
        assert_eq!(state.active, Some(existing));
    }

    #[test]
    fn set_open_selects_first_tab_when_active_is_none() {
        let t1 = task_tab("p1", 1);
        let t2 = task_tab("p1", 2);
        let mut state = SidepaneTabsState {
            tabs: vec![t1.clone(), t2],
            active: None,
            preview_tab: None,
            open: false,
        };

        state.set_open(true);
        assert!(state.open);
        assert_eq!(state.active, Some(t1.clone()));

        state.set_open(false);
        assert!(!state.open);
        assert_eq!(state.active, Some(t1));
    }

    #[test]
    fn cross_project_detection_checks_active_project() {
        let tab = task_tab("beamshift", 249);
        assert!(!tab.is_cross_project(Some("beamshift")));
        assert!(tab.is_cross_project(Some("agentic-vm")));
        assert!(tab.is_cross_project(None));
    }

    #[test]
    fn untitled_display_and_dock_pill_labels_format_cleanly() {
        assert_eq!(
            display_optional_title("", UNTITLED_TASK_LABEL),
            (UNTITLED_TASK_LABEL, true)
        );
        assert_eq!(
            display_optional_title("   ", UNTITLED_TASK_LABEL),
            (UNTITLED_TASK_LABEL, true)
        );
        assert_eq!(
            display_optional_title("  Fix bug  ", UNTITLED_TASK_LABEL),
            ("Fix bug", false)
        );

        assert_eq!(
            display_optional_title("", UNTITLED_TAB_LABEL),
            (UNTITLED_TAB_LABEL, true)
        );
        assert_eq!(
            display_optional_title("  ", UNTITLED_TAB_LABEL),
            (UNTITLED_TAB_LABEL, true)
        );
        assert_eq!(
            display_optional_title("Alpha", UNTITLED_TAB_LABEL),
            ("Alpha", false)
        );

        assert_eq!(
            format_dock_pill_label("#261", "", false),
            format!("#261 · {UNTITLED_TASK_LABEL}")
        );
        assert_eq!(
            format_dock_pill_label("M15", "   ", true),
            format!("M15 · {UNTITLED_MILESTONE_LABEL}")
        );
        assert_eq!(
            format_dock_pill_label("#261", "Short title", false),
            "#261 · Short title"
        );
        assert_eq!(
            format_dock_pill_label(
                "#261",
                "Persist open inspector tabs in localStorage across reload",
                false
            ),
            "#261 · Persist open inspector…"
        );
    }

    #[test]
    fn instant_create_defaults_match_optional_task_type_and_lane() {
        let default_req = build_instant_create_task_request(None, TaskStatusWire::Recorded, None);
        assert_eq!(default_req.title, "");
        assert_eq!(default_req.description, "");
        assert_eq!(default_req.status, Some(TaskStatusWire::Recorded));
        assert_eq!(default_req.track, Some(TaskTrackWire::Manual));
        assert_eq!(default_req.task_type, Some(TaskTypeWire::Todo));
        assert_eq!(default_req.milestone_id, None);
        assert_eq!(default_req.parent_task_id, None);

        let typed_req = build_instant_create_task_request(
            Some(15),
            TaskStatusWire::Ready,
            Some(TaskTypeWire::Bug),
        );
        assert_eq!(typed_req.title, "");
        assert_eq!(typed_req.status, Some(TaskStatusWire::Ready));
        assert_eq!(typed_req.track, Some(TaskTrackWire::Manual));
        assert_eq!(typed_req.task_type, Some(TaskTypeWire::Bug));
        assert_eq!(typed_req.milestone_id, Some(15));
    }
}
