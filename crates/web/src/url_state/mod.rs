// SPDX-License-Identifier: AGPL-3.0-only

mod query;
#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::iter;

use beamshift_contracts::{HarnessId, ProjectRecord, TaskStatusWire};
use leptos::prelude::*;
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use wasm_bindgen::JsValue;

use crate::api::encode_path_segment;
use crate::board_state::{LaneKey, MilestoneFilter};
use crate::board_task_type::TypeFilter;
use crate::chat_role::{ChatSurfaceRole, ImportTargetKind};
use crate::dashboard::VmFilter;
use crate::git_panel::GitFileKey;
use crate::host_commands::RailTab;
use crate::manager::{ActivityConcern, ExpandKey, TransferDestinationKind, TransferMode};
use crate::settings::SettingsSection;
use crate::sidepane::SidepaneTab;
use crate::supervision::SupervisionFilter;
use crate::switcher::SwitcherDialog;

pub use query::{normalize_collapsed_lanes, normalize_expanded_keys, normalize_expanded_vm_ids};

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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ChatRouteTarget {
    #[default]
    Latest,
    Selected(i64),
    NewChat,
}

impl ChatRouteTarget {
    #[must_use]
    pub const fn conversation_id(self) -> Option<i64> {
        match self {
            Self::Selected(id) => Some(id),
            Self::Latest | Self::NewChat => None,
        }
    }

    #[must_use]
    pub const fn from_optional_id(id: Option<i64>) -> Self {
        match id {
            Some(cid) => Self::Selected(cid),
            None => Self::Latest,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionsView {
    Chat { target: ChatRouteTarget },
    Terminal { tab: Option<String> },
}

impl Default for SessionsView {
    fn default() -> Self {
        Self::Chat {
            target: ChatRouteTarget::Latest,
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
        manager_chat: ChatRouteTarget,
        sessions_view: SessionsView,
        board_item: Option<BoardItem>,
    },
    Scratch {
        tab_id: String,
    },
    ScratchChat {
        target: ChatRouteTarget,
    },
    HomeTerminal {
        tab_id: String,
    },
    HostLogin {
        tab_id: String,
    },
}

impl WorkspaceTarget {
    const fn project(id: String, stage: Stage) -> Self {
        Self::Project {
            id,
            stage,
            manager_chat: ChatRouteTarget::Latest,
            sessions_view: SessionsView::Chat {
                target: ChatRouteTarget::Latest,
            },
            board_item: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrlSettingsOverlay {
    pub section: SettingsSection,
    pub selected_item_id: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UrlGitOverlay {
    pub selected_repo: Option<String>,
    pub selected_file: Option<GitFileKey>,
    pub search_query: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UrlImportOverlay {
    pub target: ImportTargetKind,
    pub harness_filter: Option<HarnessId>,
    pub search_query: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrlTransferOverlay {
    pub conversation_id: i64,
    pub(crate) mode: TransferMode,
    pub(crate) destination: TransferDestinationKind,
    pub target_project_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UrlSidepaneOverlay {
    pub open: bool,
    pub tabs: Vec<SidepaneTab>,
    pub active: Option<SidepaneTab>,
}

impl UrlSidepaneOverlay {
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        !self.open && self.tabs.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrlDraftOverlay {
    pub project_id: String,
    pub draft_id: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UrlActivityOverlay {
    pub open_concern: Option<ActivityConcern>,
    pub background_id: Option<String>,
}

impl UrlActivityOverlay {
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.open_concern.is_none() && self.background_id.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrlBoardView {
    pub query: String,
    pub milestone: MilestoneFilter,
    pub task_type: TypeFilter,
    pub blocked_only: bool,
    pub review_only: bool,
    pub phone_status: TaskStatusWire,
    pub collapsed_lanes: Vec<LaneKey>,
}

impl Default for UrlBoardView {
    fn default() -> Self {
        Self {
            query: String::new(),
            milestone: MilestoneFilter::All,
            task_type: TypeFilter::All,
            blocked_only: false,
            review_only: false,
            phone_status: TaskStatusWire::Recorded,
            collapsed_lanes: Vec::new(),
        }
    }
}

impl UrlBoardView {
    #[must_use]
    pub fn is_default(&self) -> bool {
        self.query.is_empty()
            && self.milestone == MilestoneFilter::All
            && self.task_type == TypeFilter::All
            && !self.blocked_only
            && !self.review_only
            && self.phone_status == TaskStatusWire::Recorded
            && self.collapsed_lanes.is_empty()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UrlDashboardView {
    pub(crate) vm_filter: VmFilter,
    pub expanded_vm_ids: Vec<String>,
}

impl UrlDashboardView {
    #[must_use]
    pub fn is_default(&self) -> bool {
        self.vm_filter == VmFilter::All && self.expanded_vm_ids.is_empty()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UrlSupervisionView {
    pub(crate) filter: SupervisionFilter,
}

impl UrlSupervisionView {
    #[must_use]
    pub const fn is_default(&self) -> bool {
        matches!(self.filter, SupervisionFilter::All)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UrlOverlays {
    pub settings: Option<UrlSettingsOverlay>,
    pub git: Option<UrlGitOverlay>,
    pub import: Option<UrlImportOverlay>,
    pub transfer: Option<UrlTransferOverlay>,
    pub subagent_id: Option<i64>,
    pub subagent_expanded_keys: Vec<ExpandKey>,
    pub draft: Option<UrlDraftOverlay>,
    pub sidepane: UrlSidepaneOverlay,
    pub switcher: Option<SwitcherDialog>,
    pub(crate) approvals: Option<RailTab>,
    pub activity: UrlActivityOverlay,
    pub unlock: Option<HarnessId>,
    pub expanded_keys: Vec<ExpandKey>,
    pub board_view: UrlBoardView,
    pub dashboard: UrlDashboardView,
    pub supervision: UrlSupervisionView,
}

impl UrlOverlays {
    pub fn set_subagent_id(&mut self, next: Option<i64>) {
        if self.subagent_id != next {
            self.subagent_expanded_keys.clear();
        }
        self.subagent_id = next;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrlState {
    pub target: WorkspaceTarget,
    pub view: SheetView,
    pub edit_project: Option<String>,
    pub overlays: UrlOverlays,
}

impl UrlState {
    #[must_use]
    pub fn read_current() -> Self {
        let Some(window) = web_sys::window() else {
            return Self::empty();
        };
        let pathname = window.location().pathname().unwrap_or_default();
        let search = window.location().search().unwrap_or_default();
        if search.is_empty() {
            Self::parse_url(&pathname)
        } else {
            Self::parse_url(&format!("{pathname}{search}"))
        }
    }

    #[must_use]
    pub fn parse_url(raw: &str) -> Self {
        let without_hash = raw.split_once('#').map_or(raw, |(prefix, _)| prefix);
        let (pathname, raw_query) = without_hash
            .split_once('?')
            .map_or((without_hash, ""), |(path, q)| (path, q));

        let segments: Vec<&str> = pathname
            .split('/')
            .filter(|segment| !segment.is_empty())
            .collect();

        let mut state = match segments.as_slice() {
            ["projects", "new"] => Self {
                view: SheetView::AddProject,
                ..Self::empty()
            },
            ["projects", encoded_id, "edit"] => Self {
                view: SheetView::EditProject,
                edit_project: decode_segment(encoded_id),
                ..Self::empty()
            },
            ["scratch"] | ["scratch", "chat"] => Self {
                target: WorkspaceTarget::ScratchChat {
                    target: ChatRouteTarget::Latest,
                },
                ..Self::empty()
            },
            ["scratch", "chat", "new"] => Self {
                target: WorkspaceTarget::ScratchChat {
                    target: ChatRouteTarget::NewChat,
                },
                ..Self::empty()
            },
            ["scratch", "chat", raw_cid] => Self {
                target: WorkspaceTarget::ScratchChat {
                    target: raw_cid
                        .parse::<i64>()
                        .ok()
                        .map_or(ChatRouteTarget::Latest, ChatRouteTarget::Selected),
                },
                ..Self::empty()
            },
            ["scratch", encoded_tab] => Self {
                target: decode_segment(encoded_tab).map_or(WorkspaceTarget::None, |tab_id| {
                    WorkspaceTarget::Scratch { tab_id }
                }),
                ..Self::empty()
            },
            ["home-terminal", encoded_tab] => Self {
                target: decode_segment(encoded_tab).map_or(WorkspaceTarget::None, |tab_id| {
                    WorkspaceTarget::HomeTerminal { tab_id }
                }),
                ..Self::empty()
            },
            ["login", encoded_tab] => Self {
                target: decode_segment(encoded_tab).map_or(WorkspaceTarget::None, |tab_id| {
                    WorkspaceTarget::HostLogin { tab_id }
                }),
                ..Self::empty()
            },
            ["p", encoded_project, rest @ ..] => Self {
                target: decode_segment(encoded_project)
                    .map_or(WorkspaceTarget::None, |id| parse_project_target(id, rest)),
                ..Self::empty()
            },
            _ => Self::empty(),
        };

        if !raw_query.is_empty() {
            let project_id = state.project_id().map(str::to_owned);
            state.overlays = query::parse_query(raw_query, project_id.as_deref());
            state.normalize_scoped_overlays();
        }

        state
    }

    #[must_use]
    pub fn parse_path(pathname: &str) -> Self {
        Self::parse_url(pathname)
    }

    #[must_use]
    pub fn pathname(&self) -> String {
        if self.view == SheetView::AddProject {
            return String::from("/projects/new");
        }
        if self.view == SheetView::EditProject
            && let Some(edit_id) = self
                .edit_project
                .as_deref()
                .filter(|value| !value.is_empty())
        {
            return format!("/projects/{}/edit", encode_path_segment(edit_id));
        }
        match &self.target {
            WorkspaceTarget::None => String::from("/"),
            WorkspaceTarget::Scratch { tab_id } => {
                format!("/scratch/{}", encode_path_segment(tab_id))
            }
            WorkspaceTarget::ScratchChat { target } => match target {
                ChatRouteTarget::Latest => String::from("/scratch"),
                ChatRouteTarget::Selected(cid) => format!("/scratch/chat/{cid}"),
                ChatRouteTarget::NewChat => String::from("/scratch/chat/new"),
            },
            WorkspaceTarget::HomeTerminal { tab_id } => {
                format!("/home-terminal/{}", encode_path_segment(tab_id))
            }
            WorkspaceTarget::HostLogin { tab_id } => {
                format!("/login/{}", encode_path_segment(tab_id))
            }
            WorkspaceTarget::Project {
                id,
                stage,
                manager_chat,
                sessions_view,
                board_item,
            } => {
                let encoded_project = encode_path_segment(id);
                match stage {
                    Stage::Manager => match manager_chat {
                        ChatRouteTarget::Latest => format!("/p/{encoded_project}"),
                        ChatRouteTarget::Selected(cid) => {
                            format!("/p/{encoded_project}/chat/{cid}")
                        }
                        ChatRouteTarget::NewChat => format!("/p/{encoded_project}/chat/new"),
                    },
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
                            target: ChatRouteTarget::Selected(cid),
                        } => format!("/p/{encoded_project}/sessions/chat/{cid}"),
                        SessionsView::Chat {
                            target: ChatRouteTarget::NewChat,
                        } => format!("/p/{encoded_project}/sessions/chat/new"),
                        SessionsView::Chat {
                            target: ChatRouteTarget::Latest,
                        } => format!("/p/{encoded_project}/sessions"),
                        SessionsView::Terminal { tab: Some(tab_id) } => {
                            format!(
                                "/p/{encoded_project}/sessions/terminal/{}",
                                encode_path_segment(tab_id)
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
    pub fn to_url(&self) -> String {
        let path = self.pathname();
        let search = query::serialize_query(self);
        if search.is_empty() {
            path
        } else {
            format!("{path}?{search}")
        }
    }

    #[must_use]
    pub fn to_path(&self) -> String {
        self.to_url()
    }

    #[must_use]
    pub const fn stage(&self) -> Stage {
        match &self.target {
            WorkspaceTarget::None => Stage::Manager,
            WorkspaceTarget::Project { stage, .. } => *stage,
            WorkspaceTarget::Scratch { .. }
            | WorkspaceTarget::ScratchChat { .. }
            | WorkspaceTarget::HomeTerminal { .. }
            | WorkspaceTarget::HostLogin { .. } => Stage::Sessions,
        }
    }

    #[must_use]
    pub const fn is_dashboard(&self) -> bool {
        matches!(self.target, WorkspaceTarget::None)
    }

    #[must_use]
    pub const fn is_terminal_mode(&self) -> bool {
        matches!(
            &self.target,
            WorkspaceTarget::Scratch { .. }
                | WorkspaceTarget::HomeTerminal { .. }
                | WorkspaceTarget::HostLogin { .. }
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
            WorkspaceTarget::ScratchChat { .. }
                | WorkspaceTarget::Project {
                    stage: Stage::Sessions,
                    sessions_view: SessionsView::Chat { .. },
                    ..
                }
        )
    }

    #[must_use]
    pub const fn is_chat_surface(&self) -> bool {
        matches!(
            &self.target,
            WorkspaceTarget::ScratchChat { .. }
                | WorkspaceTarget::Project {
                    stage: Stage::Manager,
                    ..
                }
                | WorkspaceTarget::Project {
                    stage: Stage::Sessions,
                    sessions_view: SessionsView::Chat { .. },
                    ..
                }
        )
    }

    #[must_use]
    pub const fn manager_chat_target(&self) -> Option<ChatRouteTarget> {
        match &self.target {
            WorkspaceTarget::Project {
                stage: Stage::Manager,
                manager_chat,
                ..
            } => Some(*manager_chat),
            WorkspaceTarget::None
            | WorkspaceTarget::Project { .. }
            | WorkspaceTarget::Scratch { .. }
            | WorkspaceTarget::ScratchChat { .. }
            | WorkspaceTarget::HomeTerminal { .. }
            | WorkspaceTarget::HostLogin { .. } => None,
        }
    }

    #[must_use]
    pub const fn manager_chat_conversation_id(&self) -> Option<i64> {
        match self.manager_chat_target() {
            Some(target) => target.conversation_id(),
            None => None,
        }
    }

    #[must_use]
    pub const fn sessions_chat_target(&self) -> Option<ChatRouteTarget> {
        match &self.target {
            WorkspaceTarget::Project {
                stage: Stage::Sessions,
                sessions_view: SessionsView::Chat { target },
                ..
            } => Some(*target),
            WorkspaceTarget::None
            | WorkspaceTarget::Project { .. }
            | WorkspaceTarget::Scratch { .. }
            | WorkspaceTarget::ScratchChat { .. }
            | WorkspaceTarget::HomeTerminal { .. }
            | WorkspaceTarget::HostLogin { .. } => None,
        }
    }

    #[must_use]
    pub const fn sessions_chat_conversation_id(&self) -> Option<i64> {
        match self.sessions_chat_target() {
            Some(target) => target.conversation_id(),
            None => None,
        }
    }

    #[must_use]
    pub const fn scratch_chat_target(&self) -> Option<ChatRouteTarget> {
        match &self.target {
            WorkspaceTarget::ScratchChat { target } => Some(*target),
            WorkspaceTarget::None
            | WorkspaceTarget::Project { .. }
            | WorkspaceTarget::Scratch { .. }
            | WorkspaceTarget::HomeTerminal { .. }
            | WorkspaceTarget::HostLogin { .. } => None,
        }
    }

    #[must_use]
    pub const fn scratch_chat_conversation_id(&self) -> Option<i64> {
        match self.scratch_chat_target() {
            Some(target) => target.conversation_id(),
            None => None,
        }
    }

    #[must_use]
    pub const fn chat_route_target(&self, role: ChatSurfaceRole) -> Option<ChatRouteTarget> {
        match role {
            ChatSurfaceRole::Manager => self.manager_chat_target(),
            ChatSurfaceRole::CodingSession => self.sessions_chat_target(),
            ChatSurfaceRole::ScratchSession => self.scratch_chat_target(),
        }
    }

    pub fn set_chat_route_target(&mut self, role: ChatSurfaceRole, next: ChatRouteTarget) {
        match (&mut self.target, role) {
            (
                WorkspaceTarget::Project {
                    stage: Stage::Manager,
                    manager_chat,
                    ..
                },
                ChatSurfaceRole::Manager,
            ) => {
                *manager_chat = next;
            }
            (
                WorkspaceTarget::Project {
                    stage: Stage::Sessions,
                    sessions_view: SessionsView::Chat { target },
                    ..
                },
                ChatSurfaceRole::CodingSession,
            )
            | (WorkspaceTarget::ScratchChat { target }, ChatSurfaceRole::ScratchSession) => {
                *target = next;
            }
            _ => {}
        }
    }

    pub const fn set_sessions_chat_conversation_id(&mut self, next_id: Option<i64>) {
        if let WorkspaceTarget::Project {
            stage: Stage::Sessions,
            sessions_view: SessionsView::Chat { target },
            ..
        } = &mut self.target
        {
            *target = ChatRouteTarget::from_optional_id(next_id);
        }
    }

    #[must_use]
    pub fn project_id(&self) -> Option<&str> {
        match &self.target {
            WorkspaceTarget::Project { id, .. } => Some(id),
            WorkspaceTarget::None
            | WorkspaceTarget::Scratch { .. }
            | WorkspaceTarget::ScratchChat { .. }
            | WorkspaceTarget::HomeTerminal { .. }
            | WorkspaceTarget::HostLogin { .. } => None,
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
            | WorkspaceTarget::Scratch { .. }
            | WorkspaceTarget::ScratchChat { .. }
            | WorkspaceTarget::HomeTerminal { .. }
            | WorkspaceTarget::HostLogin { .. } => None,
        }
    }

    #[must_use]
    pub fn scratch_tab(&self) -> Option<&str> {
        match &self.target {
            WorkspaceTarget::Scratch { tab_id } => Some(tab_id),
            WorkspaceTarget::None
            | WorkspaceTarget::Project { .. }
            | WorkspaceTarget::ScratchChat { .. }
            | WorkspaceTarget::HomeTerminal { .. }
            | WorkspaceTarget::HostLogin { .. } => None,
        }
    }

    #[must_use]
    pub const fn is_scratch_workspace(&self) -> bool {
        matches!(
            self.target,
            WorkspaceTarget::Scratch { .. } | WorkspaceTarget::ScratchChat { .. }
        )
    }

    #[must_use]
    pub fn home_terminal_tab(&self) -> Option<&str> {
        match &self.target {
            WorkspaceTarget::HomeTerminal { tab_id } => Some(tab_id),
            WorkspaceTarget::None
            | WorkspaceTarget::Project { .. }
            | WorkspaceTarget::Scratch { .. }
            | WorkspaceTarget::ScratchChat { .. }
            | WorkspaceTarget::HostLogin { .. } => None,
        }
    }

    #[must_use]
    pub fn host_login_tab(&self) -> Option<&str> {
        match &self.target {
            WorkspaceTarget::HostLogin { tab_id } => Some(tab_id),
            WorkspaceTarget::None
            | WorkspaceTarget::Project { .. }
            | WorkspaceTarget::Scratch { .. }
            | WorkspaceTarget::ScratchChat { .. }
            | WorkspaceTarget::HomeTerminal { .. } => None,
        }
    }

    #[must_use]
    pub const fn board_item(&self) -> Option<BoardItem> {
        match &self.target {
            WorkspaceTarget::Project { board_item, .. } => *board_item,
            WorkspaceTarget::None
            | WorkspaceTarget::Scratch { .. }
            | WorkspaceTarget::ScratchChat { .. }
            | WorkspaceTarget::HomeTerminal { .. }
            | WorkspaceTarget::HostLogin { .. } => None,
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
                    let was_sessions = *stage == Stage::Sessions;
                    *stage = Stage::Sessions;
                    *sessions_view = SessionsView::Terminal { tab: Some(tab) };
                    *board_item = None;
                    if was_sessions {
                        self.clear_chat_thread_overlays();
                    } else {
                        self.clear_stage_scoped_overlays();
                    }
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
        let same_project = self.project_id() == Some(project_id.as_str());
        let same_stage = same_project && self.stage() == next_stage;
        if same_stage {
            return;
        }
        if same_project {
            self.clear_stage_scoped_overlays();
        } else {
            self.clear_project_scoped_overlays();
        }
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
            | WorkspaceTarget::Scratch { .. }
            | WorkspaceTarget::ScratchChat { .. }
            | WorkspaceTarget::HomeTerminal { .. }
            | WorkspaceTarget::HostLogin { .. } => {
                let sessions_view = if preserve_terminal {
                    SessionsView::Terminal { tab: None }
                } else {
                    SessionsView::default()
                };
                self.target = WorkspaceTarget::Project {
                    id: project_id,
                    stage: next_stage,
                    manager_chat: ChatRouteTarget::Latest,
                    sessions_view,
                    board_item: None,
                };
            }
        }
    }

    pub fn switch_project(&mut self, project_id: Option<String>) {
        let same_target = match (&self.target, project_id.as_deref()) {
            (WorkspaceTarget::None, None) => true,
            (WorkspaceTarget::Project { id, .. }, Some(next_id)) => id == next_id,
            _ => false,
        };
        if !same_target {
            self.clear_project_scoped_overlays();
        }
        let stage = self.stage();
        let sessions_view = if self.is_terminal_mode() {
            SessionsView::Terminal { tab: None }
        } else {
            SessionsView::default()
        };
        self.target = project_id.map_or(WorkspaceTarget::None, |id| WorkspaceTarget::Project {
            id,
            stage,
            manager_chat: ChatRouteTarget::Latest,
            sessions_view,
            board_item: None,
        });
    }

    pub fn open_project_manager_chat(&mut self, project_id: String, target: ChatRouteTarget) {
        let same_project = self.project_id() == Some(project_id.as_str());
        let same_stage = same_project && self.stage() == Stage::Manager;
        let same_chat = same_stage && self.manager_chat_target() == Some(target);
        if !same_project {
            self.clear_project_scoped_overlays();
        } else if !same_stage {
            self.clear_stage_scoped_overlays();
        } else if !same_chat {
            self.clear_chat_thread_overlays();
            self.overlays.transfer = None;
        }
        self.target = WorkspaceTarget::Project {
            id: project_id,
            stage: Stage::Manager,
            manager_chat: target,
            sessions_view: SessionsView::default(),
            board_item: None,
        };
    }

    pub fn open_project_headless_chat(&mut self, project_id: String, conversation_id: Option<i64>) {
        self.open_project_headless_chat_target(
            project_id,
            ChatRouteTarget::from_optional_id(conversation_id),
        );
    }

    pub fn open_project_headless_chat_target(
        &mut self,
        project_id: String,
        target: ChatRouteTarget,
    ) {
        let same_project = self.project_id() == Some(project_id.as_str());
        let same_sessions_stage = same_project && self.stage() == Stage::Sessions;
        let same_chat = same_sessions_stage && self.sessions_chat_target() == Some(target);
        if !same_project {
            self.clear_project_scoped_overlays();
        } else if !same_sessions_stage {
            self.clear_stage_scoped_overlays();
        } else if !same_chat {
            self.clear_chat_thread_overlays();
        }
        self.target = WorkspaceTarget::Project {
            id: project_id,
            stage: Stage::Sessions,
            manager_chat: ChatRouteTarget::Latest,
            sessions_view: SessionsView::Chat { target },
            board_item: None,
        };
    }

    pub fn open_project_board_item(&mut self, project_id: String, item: BoardItem) {
        let same_project = self.project_id() == Some(project_id.as_str());
        let same_stage = same_project && self.stage() == Stage::Board;
        if !same_project {
            self.clear_project_scoped_overlays();
        } else if !same_stage {
            self.clear_stage_scoped_overlays();
        }
        self.target = WorkspaceTarget::Project {
            id: project_id,
            stage: Stage::Board,
            manager_chat: ChatRouteTarget::Latest,
            sessions_view: SessionsView::default(),
            board_item: Some(item),
        };
    }

    pub fn open_project_terminal(&mut self, project_id: String, tab: Option<String>) {
        let same_project = self.project_id() == Some(project_id.as_str());
        let same_sessions_stage = same_project && self.stage() == Stage::Sessions;
        if !same_project {
            self.clear_project_scoped_overlays();
        } else if !same_sessions_stage {
            self.clear_stage_scoped_overlays();
        } else {
            self.clear_chat_thread_overlays();
        }
        self.target = WorkspaceTarget::Project {
            id: project_id,
            stage: Stage::Sessions,
            manager_chat: ChatRouteTarget::Latest,
            sessions_view: SessionsView::Terminal { tab },
            board_item: None,
        };
    }

    pub fn open_scratch_terminal(&mut self, tab_id: String) {
        self.clear_project_scoped_overlays();
        self.target = WorkspaceTarget::Scratch { tab_id };
    }

    pub fn open_scratch_chat_target(&mut self, target: ChatRouteTarget) {
        let same_scratch_chat = matches!(self.target, WorkspaceTarget::ScratchChat { .. });
        let same_target = self.scratch_chat_target() == Some(target);
        if !same_scratch_chat {
            self.clear_project_scoped_overlays();
        } else if !same_target {
            self.clear_chat_thread_overlays();
        }
        self.target = WorkspaceTarget::ScratchChat { target };
    }

    pub fn open_home_terminal(&mut self, tab_id: String) {
        self.clear_project_scoped_overlays();
        self.target = WorkspaceTarget::HomeTerminal { tab_id };
    }

    pub fn open_host_login_terminal(&mut self, tab_id: String) {
        self.clear_project_scoped_overlays();
        self.overlays.settings = None;
        self.overlays.switcher = None;
        self.overlays.unlock = None;
        self.close_sheet();
        self.target = WorkspaceTarget::HostLogin { tab_id };
    }

    pub fn close_sheet(&mut self) {
        self.view = SheetView::None;
        self.edit_project = None;
    }

    pub fn clear_chat_thread_overlays(&mut self) {
        self.overlays.subagent_id = None;
        self.overlays.subagent_expanded_keys.clear();
        self.overlays.activity = UrlActivityOverlay::default();
        self.overlays.expanded_keys.clear();
    }

    pub fn clear_stage_scoped_overlays(&mut self) {
        self.clear_chat_thread_overlays();
        self.overlays.git = None;
        self.overlays.transfer = None;
        self.overlays.board_view = UrlBoardView::default();
        self.overlays.dashboard = UrlDashboardView::default();
        self.overlays.supervision = UrlSupervisionView::default();
    }

    pub fn clear_project_scoped_overlays(&mut self) {
        self.clear_stage_scoped_overlays();
        self.overlays.import = None;
    }

    pub fn normalize_scoped_overlays(&mut self) {
        if !self.is_dashboard() {
            self.overlays.dashboard = UrlDashboardView::default();
        }
        if !matches!(
            self.target,
            WorkspaceTarget::Project {
                stage: Stage::Supervision,
                ..
            }
        ) {
            self.overlays.supervision = UrlSupervisionView::default();
        }
        if !matches!(
            self.target,
            WorkspaceTarget::Project {
                stage: Stage::Board,
                ..
            }
        ) {
            self.overlays.board_view = UrlBoardView::default();
        }
        if !matches!(
            self.target,
            WorkspaceTarget::Project {
                stage: Stage::Sessions,
                ..
            }
        ) {
            self.overlays.git = None;
        }
        if !matches!(self.target, WorkspaceTarget::Project { .. }) {
            self.overlays.import = None;
        }
        if !matches!(
            self.target,
            WorkspaceTarget::Project {
                stage: Stage::Manager,
                ..
            }
        ) {
            self.overlays.transfer = None;
        }
        if !self.is_chat_surface() {
            self.clear_chat_thread_overlays();
        } else if self.overlays.subagent_id.is_none() {
            self.overlays.subagent_expanded_keys.clear();
        }
    }

    pub fn write_replace(&self) {
        let Some(window) = web_sys::window() else {
            return;
        };
        let Ok(history) = window.history() else {
            return;
        };
        let next_url = self.to_url();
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
    fn empty() -> Self {
        Self {
            target: WorkspaceTarget::None,
            view: SheetView::None,
            edit_project: None,
            overlays: UrlOverlays::default(),
        }
    }
}

pub(crate) fn apply_inbound_url_sync<T: Clone + PartialEq>(
    prev: Option<&T>,
    current: &T,
    existing: &T,
) -> Option<T> {
    (prev.is_some_and(|previous| previous != current) && existing != current)
        .then(|| current.clone())
}

pub(crate) fn apply_outbound_url_sync<T: Clone + PartialEq>(
    prev: Option<&T>,
    current: &T,
    url_current: &T,
) -> Option<T> {
    (prev.is_some_and(|previous| previous != current) && url_current != current)
        .then(|| current.clone())
}

pub fn sync_signal_with_url<T>(
    signal: RwSignal<T>,
    url_state: ReadSignal<UrlState>,
    set_url_state: WriteSignal<UrlState>,
    read_url: impl Fn(&UrlState) -> T + Copy + 'static,
    write_url: impl Fn(&mut UrlState, T) + Copy + 'static,
) where
    T: Clone + PartialEq + Send + Sync + 'static,
{
    let inbound = Effect::new(move |prev: Option<T>| {
        let current = url_state.with(read_url);
        let next = signal
            .with_untracked(|existing| apply_inbound_url_sync(prev.as_ref(), &current, existing));
        if let Some(updated) = next {
            signal.set(updated);
        }
        current
    });
    let outbound = Effect::new(move |prev: Option<T>| {
        let current = signal.get();
        let next = url_state.with_untracked(|state| {
            let url_current = read_url(state);
            apply_outbound_url_sync(prev.as_ref(), &current, &url_current)
        });
        if let Some(updated) = next {
            set_url_state.update(|state| write_url(state, updated));
        }
        current
    });
    on_cleanup(move || {
        inbound.stop();
        outbound.stop();
    });
}

pub fn sync_hash_set_with_url<T>(
    signal: RwSignal<HashSet<T>>,
    url_state: ReadSignal<UrlState>,
    set_url_state: WriteSignal<UrlState>,
    read_url: impl Fn(&UrlState) -> Vec<T> + Copy + 'static,
    write_url: impl Fn(&mut UrlState, Vec<T>) + Copy + 'static,
    normalize: impl Fn(&HashSet<T>) -> Vec<T> + Copy + 'static,
) where
    T: Clone + Eq + std::hash::Hash + Send + Sync + 'static,
{
    let inbound = Effect::new(move |prev: Option<Vec<T>>| {
        let current = url_state.with(read_url);
        if prev.as_ref().is_some_and(|previous| previous != &current) {
            let matches_signal = signal.with_untracked(|existing| normalize(existing) == current);
            if !matches_signal {
                signal.set(current.iter().cloned().collect());
            }
        }
        current
    });
    let outbound = Effect::new(move |prev: Option<Vec<T>>| {
        let current = signal.with(normalize);
        if prev.as_ref().is_some_and(|previous| previous != &current)
            && url_state.with_untracked(|state| read_url(state) != current)
        {
            set_url_state.update(|state| write_url(state, current.clone()));
        }
        current
    });
    on_cleanup(move || {
        inbound.stop();
        outbound.stop();
    });
}

fn parse_project_target(id: String, rest: &[&str]) -> WorkspaceTarget {
    match rest {
        ["chat", "new"] => WorkspaceTarget::Project {
            id,
            stage: Stage::Manager,
            manager_chat: ChatRouteTarget::NewChat,
            sessions_view: SessionsView::default(),
            board_item: None,
        },
        ["chat", raw_cid] => WorkspaceTarget::Project {
            id,
            stage: Stage::Manager,
            manager_chat: raw_cid
                .parse::<i64>()
                .ok()
                .map_or(ChatRouteTarget::Latest, ChatRouteTarget::Selected),
            sessions_view: SessionsView::default(),
            board_item: None,
        },
        ["board", item @ ..] => WorkspaceTarget::Project {
            id,
            stage: Stage::Board,
            manager_chat: ChatRouteTarget::Latest,
            sessions_view: SessionsView::default(),
            board_item: parse_board_item(item),
        },
        ["supervision"] => WorkspaceTarget::project(id, Stage::Supervision),
        ["sessions"] | ["sessions", "chat"] => WorkspaceTarget::Project {
            id,
            stage: Stage::Sessions,
            manager_chat: ChatRouteTarget::Latest,
            sessions_view: SessionsView::Chat {
                target: ChatRouteTarget::Latest,
            },
            board_item: None,
        },
        ["sessions", "chat", "new"] => WorkspaceTarget::Project {
            id,
            stage: Stage::Sessions,
            manager_chat: ChatRouteTarget::Latest,
            sessions_view: SessionsView::Chat {
                target: ChatRouteTarget::NewChat,
            },
            board_item: None,
        },
        ["sessions", "chat", raw_cid] => WorkspaceTarget::Project {
            id,
            stage: Stage::Sessions,
            manager_chat: ChatRouteTarget::Latest,
            sessions_view: SessionsView::Chat {
                target: raw_cid
                    .parse::<i64>()
                    .ok()
                    .map_or(ChatRouteTarget::Latest, ChatRouteTarget::Selected),
            },
            board_item: None,
        },
        ["sessions", "terminal"] | ["terminal"] => WorkspaceTarget::Project {
            id,
            stage: Stage::Sessions,
            manager_chat: ChatRouteTarget::Latest,
            sessions_view: SessionsView::Terminal { tab: None },
            board_item: None,
        },
        ["sessions", "terminal", encoded_tab] | ["terminal", encoded_tab] => {
            WorkspaceTarget::Project {
                id,
                stage: Stage::Sessions,
                manager_chat: ChatRouteTarget::Latest,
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
