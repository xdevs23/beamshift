// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, HashSet};

use beamshift_contracts::{
    EffectivePermissionsDto, GitFileGroupWire, HarnessId, InvalidHarnessId, MeResponse,
    ProjectRecord, ProjectSourceKindWire, TaskStatusWire, TaskTypeWire,
};

use crate::access::ResolvedAccess;
use crate::board_state::{LaneKey, MilestoneFilter};
use crate::board_task_type::TypeFilter;
use crate::chat_role::ChatSurfaceRole;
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

use super::query::{
    MAX_URL_COLLAPSED_LANES, MAX_URL_EXPANDED_KEYS, MAX_URL_EXPANDED_VMS, MAX_URL_SIDEPANE_TABS,
};
use super::{
    ChatRouteTarget, SessionsView, SheetView, Stage, UrlActivityOverlay, UrlBoardView,
    UrlDashboardView, UrlDraftOverlay, UrlGitOverlay, UrlImportOverlay, UrlSettingsOverlay,
    UrlSidepaneOverlay, UrlState, UrlSupervisionView, UrlTransferOverlay, WorkspaceTarget,
    apply_inbound_url_sync, apply_outbound_url_sync, normalize_collapsed_lanes,
    normalize_expanded_keys, normalize_expanded_vm_ids,
};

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
fn manager_and_sessions_chat_routes_parse_and_serialize() {
    let mgr_default = UrlState::parse_url("/p/proj-1");
    assert_eq!(mgr_default.stage(), Stage::Manager);
    assert_eq!(
        mgr_default.manager_chat_target(),
        Some(ChatRouteTarget::Latest)
    );
    assert_eq!(mgr_default.manager_chat_conversation_id(), None);
    assert_eq!(mgr_default.to_url(), "/p/proj-1");

    let mgr_selected = UrlState::parse_url("/p/proj-1/chat/58");
    assert_eq!(mgr_selected.stage(), Stage::Manager);
    assert_eq!(
        mgr_selected.manager_chat_target(),
        Some(ChatRouteTarget::Selected(58))
    );
    assert_eq!(mgr_selected.manager_chat_conversation_id(), Some(58));
    assert_eq!(mgr_selected.to_url(), "/p/proj-1/chat/58");

    let mgr_new = UrlState::parse_url("/p/proj-1/chat/new");
    assert_eq!(mgr_new.stage(), Stage::Manager);
    assert_eq!(
        mgr_new.manager_chat_target(),
        Some(ChatRouteTarget::NewChat)
    );
    assert_eq!(mgr_new.manager_chat_conversation_id(), None);
    assert_eq!(mgr_new.to_url(), "/p/proj-1/chat/new");

    let mgr_bad = UrlState::parse_url("/p/proj-1/chat/nope");
    assert_eq!(mgr_bad.manager_chat_target(), Some(ChatRouteTarget::Latest));
    assert_eq!(mgr_bad.to_url(), "/p/proj-1");

    let sess_new = UrlState::parse_url("/p/proj-1/sessions/chat/new");
    assert_eq!(sess_new.stage(), Stage::Sessions);
    assert!(sess_new.is_headless_chat_mode());
    assert_eq!(
        sess_new.sessions_chat_target(),
        Some(ChatRouteTarget::NewChat)
    );
    assert_eq!(sess_new.sessions_chat_conversation_id(), None);
    assert_eq!(sess_new.to_url(), "/p/proj-1/sessions/chat/new");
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

#[test]
fn manager_overlays_and_expanded_keys_round_trip() -> Result<(), InvalidHarnessId> {
    let mut state = UrlState::parse_url("/p/beamshift/chat/58");
    state.overlays.settings = Some(UrlSettingsOverlay {
        section: SettingsSection::Roles,
        selected_item_id: Some(7),
    });
    state.overlays.import = Some(UrlImportOverlay {
        target: crate::chat_role::ImportTargetKind::Manager,
        harness_filter: Some(HarnessId::parse("cc")?),
        search_query: String::from("fix login & oauth"),
    });
    state.overlays.transfer = Some(UrlTransferOverlay {
        conversation_id: 58,
        mode: TransferMode::Fork,
        destination: TransferDestinationKind::Existing,
        target_project_id: Some(String::from("other-proj")),
    });
    state.overlays.subagent_id = Some(91);
    state.overlays.draft = Some(UrlDraftOverlay {
        project_id: String::from("beamshift"),
        draft_id: 14,
    });
    state.overlays.sidepane = UrlSidepaneOverlay {
        open: true,
        tabs: vec![
            SidepaneTab::Task {
                project_id: String::from("beamshift"),
                task_id: 296,
            },
            SidepaneTab::Milestone {
                project_id: String::from("other:proj"),
                milestone_id: 3,
            },
            SidepaneTab::CreateMilestone {
                project_id: String::from("beamshift"),
            },
        ],
        active: Some(SidepaneTab::Milestone {
            project_id: String::from("other:proj"),
            milestone_id: 3,
        }),
    };
    state.overlays.switcher = Some(SwitcherDialog::AllSessions);
    state.overlays.approvals = Some(RailTab::Recent);
    state.overlays.activity = UrlActivityOverlay {
        open_concern: Some(ActivityConcern::Workflows),
        background_id: Some(String::from("cmd:1,a=b")),
    };
    state.overlays.unlock = Some(HarnessId::parse("agy")?);
    let expanded_set = HashSet::from([
        ExpandKey::Chain(ChainStableId::Tool(ToolStableId::Call(String::from(
            "call:1,2",
        )))),
        ExpandKey::ErrorGroup(ToolStableId::Call(String::from("err-group-1"))),
        ExpandKey::ErrorGroup(ToolStableId::Block(77)),
        ExpandKey::Chain(ChainStableId::Thinking(ThinkingStableId::TurnSlot {
            turn_anchor: 12,
            ordinal: 3,
        })),
        ExpandKey::ThinkingStep(ThinkingStableId::Tool(ToolStableId::Block(44))),
        ExpandKey::Tool(ToolStableId::Block(99)),
        ExpandKey::SchemaBatch(ToolStableId::Call(String::from("schema_9"))),
        ExpandKey::MilestoneRaw(ToolStableId::Block(108)),
        ExpandKey::SkillInjection(112),
        ExpandKey::SystemNotice(118),
    ]);
    state.overlays.expanded_keys = normalize_expanded_keys(&expanded_set);
    let encoded = state.to_url();
    assert!(encoded.starts_with("/p/beamshift/chat/58?"));
    assert!(encoded.contains("settings=roles:7"));
    assert!(encoded.contains("subagent=91"));
    assert!(encoded.contains("draft=14"));
    assert!(encoded.contains("sp=1"));
    assert!(encoded.contains("sp_tabs=t:296,p:other%3Aproj:m:3,new-m"));
    assert!(encoded.contains("sp_active=p:other%3Aproj:m:3"));
    assert!(encoded.contains("switcher=sessions"));
    assert!(encoded.contains("approvals=recent"));
    assert!(encoded.contains("activity=workflows"));
    assert!(encoded.contains("transfer=58"));
    assert!(encoded.contains("transfer_mode=fork"));
    assert!(encoded.contains("transfer_to=other-proj"));
    assert!(encoded.contains("unlock=agy"));

    let reparsed = UrlState::parse_url(&encoded);
    assert_eq!(reparsed, state);
    assert_eq!(reparsed.to_url(), encoded);
    Ok(())
}

#[test]
fn sessions_git_drawer_board_filters_dashboard_and_supervision_round_trip() {
    let mut sessions = UrlState::parse_url("/p/proj-1/sessions/chat/42");
    sessions.overlays.git = Some(UrlGitOverlay {
        selected_repo: None,
        selected_file: Some(GitFileKey {
            group: GitFileGroupWire::Unstaged,
            path: String::from("crates/web/src/url state:2.rs"),
            old_path: None,
        }),
        search_query: String::from("url"),
    });
    let sessions_url = sessions.to_url();
    assert_eq!(
        sessions_url,
        "/p/proj-1/sessions/chat/42?git=1&git_file=u:crates/web/src/url%20state:2.rs&git_q=url"
    );
    assert_eq!(UrlState::parse_url(&sessions_url), sessions);

    let mut board = UrlState::parse_url("/p/proj-1/board/task/7");
    board.overlays.board_view = UrlBoardView {
        query: String::from("auth bug"),
        milestone: MilestoneFilter::Lane(LaneKey::Milestone(5)),
        task_type: TypeFilter::Only(TaskTypeWire::Bug),
        blocked_only: true,
        review_only: true,
        phone_status: TaskStatusWire::InReview,
        collapsed_lanes: vec![LaneKey::Unassigned, LaneKey::Milestone(2)],
    };
    let board_url = board.to_url();
    assert_eq!(
        board_url,
        "/p/proj-1/board/task/7?bb=1&bc=u,2&bm=5&bq=auth%20bug&br=1&bs=in_review&bt=bug"
    );
    assert_eq!(UrlState::parse_url(&board_url), board);

    let mut dash = UrlState::parse_url("/");
    dash.overlays.dashboard = UrlDashboardView {
        vm_filter: VmFilter::NeedsAttention,
        expanded_vm_ids: vec![String::from("vm-a"), String::from("vm-b")],
    };
    dash.overlays.draft = Some(UrlDraftOverlay {
        project_id: String::from("beamshift"),
        draft_id: 9,
    });
    let dash_url = dash.to_url();
    assert_eq!(
        dash_url,
        "/?draft=p:beamshift:9&vm=vm-a,vm-b&vm_filter=attention"
    );
    assert_eq!(UrlState::parse_url(&dash_url), dash);

    let mut sup = UrlState::parse_url("/p/proj-1/supervision");
    sup.overlays.supervision = UrlSupervisionView {
        filter: SupervisionFilter::Approvals,
    };
    let sup_url = sup.to_url();
    assert_eq!(sup_url, "/p/proj-1/supervision?sup=approvals");
    assert_eq!(UrlState::parse_url(&sup_url), sup);
}

#[test]
fn sidepane_omits_redundant_single_board_tab_and_encodes_collapsed_or_multi_tab() {
    let mut single = UrlState::parse_url("/p/p1/board/task/12");
    single.overlays.sidepane = UrlSidepaneOverlay {
        open: true,
        tabs: vec![SidepaneTab::Task {
            project_id: String::from("p1"),
            task_id: 12,
        }],
        active: Some(SidepaneTab::Task {
            project_id: String::from("p1"),
            task_id: 12,
        }),
    };
    assert_eq!(single.to_url(), "/p/p1/board/task/12");

    let mut collapsed = UrlState::parse_url("/p/p1/board");
    collapsed.overlays.sidepane = UrlSidepaneOverlay {
        open: false,
        tabs: vec![SidepaneTab::Task {
            project_id: String::from("p1"),
            task_id: 12,
        }],
        active: Some(SidepaneTab::Task {
            project_id: String::from("p1"),
            task_id: 12,
        }),
    };
    assert_eq!(collapsed.to_url(), "/p/p1/board?sp=0&sp_tabs=t:12");
    assert_eq!(UrlState::parse_url(&collapsed.to_url()), collapsed);

    let mut multi = UrlState::parse_url("/p/p1/board/task/12");
    multi.overlays.sidepane = UrlSidepaneOverlay {
        open: true,
        tabs: vec![
            SidepaneTab::Task {
                project_id: String::from("p1"),
                task_id: 12,
            },
            SidepaneTab::Milestone {
                project_id: String::from("p1"),
                milestone_id: 3,
            },
        ],
        active: Some(SidepaneTab::Task {
            project_id: String::from("p1"),
            task_id: 12,
        }),
    };
    assert_eq!(multi.to_url(), "/p/p1/board/task/12?sp=1&sp_tabs=t:12,m:3");
    assert_eq!(UrlState::parse_url(&multi.to_url()), multi);
}

#[test]
fn default_states_are_omitted_and_malformed_or_mismatched_params_are_ignored() {
    let idle = UrlState::parse_url("/p/beamshift/chat/58#ignored-hash");
    assert_eq!(idle.to_url(), "/p/beamshift/chat/58");

    let noisy = UrlState::parse_url(
        "/p/beamshift/board?git=1&transfer=5&subagent=9&vm=v1&sup=active&settings=bogus&switcher=nope&exp=bad:token",
    );
    assert_eq!(noisy.to_url(), "/p/beamshift/board");
    assert!(noisy.overlays.git.is_none());
    assert!(noisy.overlays.transfer.is_none());
    assert!(noisy.overlays.subagent_id.is_none());
    assert!(noisy.overlays.dashboard.is_default());
    assert!(noisy.overlays.supervision.is_default());
    assert!(noisy.overlays.settings.is_none());
    assert!(noisy.overlays.switcher.is_none());
    assert!(noisy.overlays.expanded_keys.is_empty());
}

#[test]
fn bounded_normalizers_sort_dedup_and_cap_deterministically() {
    let mut expanded = HashSet::new();
    for id in 0..(MAX_URL_EXPANDED_KEYS + 10) {
        expanded.extend(std::iter::once(ExpandKey::Tool(ToolStableId::Block(
            i64::try_from(id).unwrap_or(0),
        ))));
    }
    let norm_exp = normalize_expanded_keys(&expanded);
    assert_eq!(norm_exp.len(), MAX_URL_EXPANDED_KEYS);
    assert_eq!(norm_exp, normalize_expanded_keys(&expanded));

    let mut lanes = HashSet::new();
    lanes.extend(std::iter::once(LaneKey::Unassigned));
    for id in 0..(MAX_URL_COLLAPSED_LANES + 5) {
        lanes.extend(std::iter::once(LaneKey::Milestone(
            i64::try_from(id).unwrap_or(0),
        )));
    }
    let norm_lanes = normalize_collapsed_lanes(&lanes);
    assert_eq!(norm_lanes.len(), MAX_URL_COLLAPSED_LANES);
    assert_eq!(norm_lanes.first(), Some(&LaneKey::Unassigned));

    let mut vms = HashSet::new();
    for id in 0..(MAX_URL_EXPANDED_VMS + 5) {
        vms.extend(std::iter::once(format!("vm-{id:02}")));
    }
    let norm_vms = normalize_expanded_vm_ids(&vms);
    assert_eq!(norm_vms.len(), MAX_URL_EXPANDED_VMS);
    assert_eq!(norm_vms.first().map(String::as_str), Some("vm-00"));

    let tabs_csv: String = (0..(MAX_URL_SIDEPANE_TABS + 8))
        .map(|i| format!("t:{i}"))
        .collect::<Vec<_>>()
        .join(",");
    let parsed_tabs = UrlState::parse_url(&format!("/p/p1?sp=1&sp_tabs={tabs_csv}"));
    assert_eq!(
        parsed_tabs.overlays.sidepane.tabs.len(),
        MAX_URL_SIDEPANE_TABS
    );
}

#[test]
fn stage_and_project_navigation_preserves_global_and_clears_scoped_overlays() {
    let mut state = UrlState::parse_url(
        "/p/p1/chat/12?activity=subagents&approvals=open&exp=T:b:5&import=1&settings=appearance&sp=1&sp_tabs=t:1&subagent=4&transfer=12",
    );
    state.enter_project_stage(String::from("p1"), Stage::Board);
    assert_eq!(state.stage(), Stage::Board);
    assert!(state.overlays.settings.is_some());
    assert_eq!(state.overlays.approvals, Some(RailTab::Open));
    assert!(state.overlays.sidepane.open);
    assert!(state.overlays.import.is_some());
    assert!(state.overlays.subagent_id.is_none());
    assert!(state.overlays.activity.is_empty());
    assert!(state.overlays.expanded_keys.is_empty());
    assert!(state.overlays.transfer.is_none());

    state.switch_project(Some(String::from("p2")));
    assert!(state.overlays.import.is_none());
    assert!(state.overlays.settings.is_some());
    assert!(state.overlays.sidepane.open);

    state.open_project_headless_chat_target(String::from("p2"), ChatRouteTarget::NewChat);
    assert_eq!(
        state.chat_route_target(ChatSurfaceRole::CodingSession),
        Some(ChatRouteTarget::NewChat)
    );
    assert_eq!(state.pathname(), "/p/p2/sessions/chat/new");
}

#[test]
fn access_reconciliation_preserves_compatible_overlays_and_prunes_forbidden_ones() {
    let me = MeResponse {
        link_id: 2,
        label: Some(String::from("Reviewer")),
        role_id: 2,
        role_name: String::from("Project Reviewer"),
        effective: EffectivePermissionsDto {
            global_permission_ids: Vec::new(),
            project_permission_ids: BTreeMap::from([(String::from("beamshift"), vec![7])]),
        },
        schema: crate::access::tests::builtin_schema(),
    };
    let access = ResolvedAccess::from_me(me);
    let projects = vec![ProjectRecord {
        id: String::from("beamshift"),
        name: String::from("Beamshift"),
        root_path: String::from("/srv/beamshift"),
        source_kind: ProjectSourceKindWire::Local,
        remote_url: None,
        git_backed: false,
        has_managed_files: false,
        created_at: 1,
        updated_at: 1,
    }];

    let input = UrlState::parse_url(
        "/p/beamshift/sessions/chat/9?approvals=open&draft=p:other:5&git=1&settings=roles:1&sp=1&sp_tabs=t:10,p:other:t:2&switcher=sessions&unlock=cc",
    );
    let reconciled = access.reconcile_url_for_access(&input, &projects);
    let Some(next) = reconciled else {
        panic!("expected access reconciliation to update disallowed stage and overlays");
    };
    assert_eq!(next.stage(), Stage::Board);
    assert_eq!(next.project_id(), Some("beamshift"));
    assert_eq!(next.overlays.approvals, None);
    assert_eq!(next.overlays.unlock, None);
    assert_eq!(next.overlays.git, None);
    assert_eq!(next.overlays.draft, None);
    assert_eq!(next.overlays.switcher, Some(SwitcherDialog::AllSessions));
    assert_eq!(
        next.overlays.settings,
        Some(UrlSettingsOverlay {
            section: SettingsSection::Appearance,
            selected_item_id: None,
        })
    );
    assert_eq!(
        next.overlays.sidepane.tabs,
        vec![SidepaneTab::Task {
            project_id: String::from("beamshift"),
            task_id: 10,
        }]
    );
}

#[test]
fn settings_variants_transfer_new_project_sheets_and_git_sessions_scope_work() {
    let links = UrlState::parse_url("/projects/new?settings=links:42&switcher=projects");
    assert_eq!(
        links.overlays.settings,
        Some(UrlSettingsOverlay {
            section: SettingsSection::Links,
            selected_item_id: Some(42),
        })
    );
    assert_eq!(links.overlays.switcher, Some(SwitcherDialog::AllProjects));
    assert_eq!(
        links.to_url(),
        "/projects/new?settings=links:42&switcher=projects"
    );

    let settings_alias = UrlState::parse_url("/?settings=1");
    assert_eq!(
        settings_alias.overlays.settings,
        Some(UrlSettingsOverlay {
            section: SettingsSection::Appearance,
            selected_item_id: None,
        })
    );
    assert_eq!(settings_alias.to_url(), "/?settings=appearance");

    let models_settings = UrlState::parse_url("/?settings=models");
    assert_eq!(
        models_settings.overlays.settings,
        Some(UrlSettingsOverlay {
            section: SettingsSection::Models,
            selected_item_id: None,
        })
    );
    assert_eq!(models_settings.to_url(), "/?settings=models");

    let new_dest = UrlState::parse_url(
        "/p/p1/chat/3?transfer=3&transfer_dest=new&transfer_mode=fork&transfer_to=ignored",
    );
    assert_eq!(
        new_dest.overlays.transfer,
        Some(UrlTransferOverlay {
            conversation_id: 3,
            mode: TransferMode::Fork,
            destination: TransferDestinationKind::NewProject,
            target_project_id: None,
        })
    );
    assert_eq!(
        new_dest.to_url(),
        "/p/p1/chat/3?transfer=3&transfer_dest=new&transfer_mode=fork"
    );

    let mut sessions = UrlState::parse_url(
        "/p/p1/sessions/chat/7?activity=background&bg=cmd1&exp=T:b:1&git=1&git_file=s:src/lib.rs",
    );
    sessions.open_project_terminal(String::from("p1"), Some(String::from("tab-1")));
    assert!(sessions.overlays.git.is_some());
    assert!(sessions.overlays.activity.is_empty());
    assert!(sessions.overlays.expanded_keys.is_empty());
    assert_eq!(
        sessions.to_url(),
        "/p/p1/sessions/terminal/tab-1?git=1&git_file=s:src/lib.rs"
    );
}

#[test]
fn url_sync_step_helpers_prevent_initial_clobber_and_handle_outbound_and_popstate() {
    let initial = Some(SwitcherDialog::AllProjects);
    assert_eq!(apply_inbound_url_sync(None, &initial, &initial), None);
    assert_eq!(apply_outbound_url_sync(None, &initial, &initial), None);

    let next_from_user = Some(SwitcherDialog::AllSessions);
    assert_eq!(
        apply_outbound_url_sync(Some(&initial), &next_from_user, &initial),
        Some(next_from_user)
    );
    assert_eq!(
        apply_inbound_url_sync(Some(&initial), &next_from_user, &next_from_user),
        None
    );

    let popstate_closed = None;
    assert_eq!(
        apply_inbound_url_sync(Some(&next_from_user), &popstate_closed, &next_from_user),
        Some(None)
    );
    assert_eq!(
        apply_outbound_url_sync(Some(&next_from_user), &popstate_closed, &popstate_closed),
        None
    );
}

#[test]
fn host_login_url_roundtrips_and_clears_blocking_overlays() {
    let parsed = UrlState::parse_url("/login/tab-auth-1");
    assert_eq!(parsed.host_login_tab(), Some("tab-auth-1"));
    assert_eq!(parsed.stage(), Stage::Sessions);
    assert!(parsed.is_terminal_mode());
    assert_eq!(parsed.to_url(), "/login/tab-auth-1");

    let mut state = UrlState::parse_url(
        "/p/p1/sessions/chat/7?settings=harnesses&switcher=projects&git=1&import=1&transfer=7",
    );
    state.view = SheetView::AddProject;
    assert!(state.overlays.settings.is_some());
    assert!(state.overlays.switcher.is_some());
    assert!(state.overlays.git.is_some());
    assert!(state.overlays.import.is_some());

    state.open_host_login_terminal(String::from("login-tab-9"));
    assert_eq!(state.host_login_tab(), Some("login-tab-9"));
    assert_eq!(state.overlays.settings, None);
    assert_eq!(state.overlays.switcher, None);
    assert_eq!(state.overlays.git, None);
    assert_eq!(state.overlays.import, None);
    assert_eq!(state.overlays.transfer, None);
    assert_eq!(state.overlays.unlock, None);
    assert_eq!(state.view, SheetView::None);
    assert_eq!(state.to_url(), "/login/login-tab-9");
}

#[test]
fn home_terminal_url_roundtrips_and_clears_project_overlays() {
    let parsed = UrlState::parse_url("/home-terminal/tab-home-1");
    assert_eq!(parsed.home_terminal_tab(), Some("tab-home-1"));
    assert_eq!(parsed.project_id(), None);
    assert_eq!(parsed.stage(), Stage::Sessions);
    assert!(parsed.is_terminal_mode());
    assert!(!parsed.is_headless_chat_mode());
    assert!(!parsed.is_scratch_workspace());
    assert_eq!(parsed.to_url(), "/home-terminal/tab-home-1");

    let mut state = UrlState::parse_url("/p/p1/sessions/chat/7?git=1&import=1");
    state.open_home_terminal(String::from("tab-home-2"));
    assert_eq!(state.home_terminal_tab(), Some("tab-home-2"));
    assert_eq!(state.project_id(), None);
    assert_eq!(state.overlays.git, None);
    assert_eq!(state.overlays.import, None);
    assert_eq!(state.to_url(), "/home-terminal/tab-home-2");
}

#[test]
fn scratch_chat_urls_round_trip_and_preserve_scratch_terminal_tabs() {
    let latest = UrlState::parse_path("/scratch");
    assert_eq!(
        latest.target,
        WorkspaceTarget::ScratchChat {
            target: ChatRouteTarget::Latest
        }
    );
    assert!(latest.is_headless_chat_mode());
    assert!(latest.is_chat_surface());
    assert!(!latest.is_terminal_mode());
    assert!(latest.is_scratch_workspace());
    assert_eq!(latest.project_id(), None);
    assert_eq!(latest.to_url(), "/scratch");

    let latest_alias = UrlState::parse_path("/scratch/chat");
    assert_eq!(latest_alias.target, latest.target);
    assert_eq!(latest_alias.to_url(), "/scratch");

    let new_chat = UrlState::parse_path("/scratch/chat/new");
    assert_eq!(
        new_chat.target,
        WorkspaceTarget::ScratchChat {
            target: ChatRouteTarget::NewChat
        }
    );
    assert_eq!(
        new_chat.chat_route_target(ChatSurfaceRole::ScratchSession),
        Some(ChatRouteTarget::NewChat)
    );
    assert_eq!(new_chat.to_url(), "/scratch/chat/new");

    let selected = UrlState::parse_path("/scratch/chat/42");
    assert_eq!(
        selected.target,
        WorkspaceTarget::ScratchChat {
            target: ChatRouteTarget::Selected(42)
        }
    );
    assert_eq!(selected.scratch_chat_conversation_id(), Some(42));
    assert_eq!(selected.to_url(), "/scratch/chat/42");

    let terminal_tab = UrlState::parse_path("/scratch/tab-9");
    assert_eq!(
        terminal_tab.target,
        WorkspaceTarget::Scratch {
            tab_id: String::from("tab-9")
        }
    );
    assert!(terminal_tab.is_terminal_mode());
    assert!(!terminal_tab.is_headless_chat_mode());
    assert_eq!(terminal_tab.to_url(), "/scratch/tab-9");

    let mut nav = UrlState::parse_url("/p/p1/sessions/chat/7?git=1&import=1");
    nav.open_scratch_chat_target(ChatRouteTarget::Selected(88));
    assert_eq!(nav.overlays.git, None);
    assert_eq!(nav.overlays.import, None);
    assert_eq!(nav.to_url(), "/scratch/chat/88");
}

#[test]
fn subagent_drawer_expanded_keys_round_trip_and_scope_to_open_subagent() {
    let mut state = UrlState::parse_url("/p/beamshift/chat/58");
    state.overlays.subagent_id = Some(91);
    let keys = HashSet::from([
        ExpandKey::SkillInjection(404),
        ExpandKey::Tool(ToolStableId::Block(17)),
    ]);
    state.overlays.subagent_expanded_keys = normalize_expanded_keys(&keys);

    let encoded = state.to_url();
    assert_eq!(
        encoded,
        "/p/beamshift/chat/58?sexp=I:404,T:b:17&subagent=91"
    );

    let reparsed = UrlState::parse_url(&encoded);
    assert_eq!(reparsed, state);
    assert_eq!(
        reparsed.overlays.subagent_expanded_keys,
        vec![
            ExpandKey::SkillInjection(404),
            ExpandKey::Tool(ToolStableId::Block(17)),
        ]
    );

    let direct_skill = UrlState::parse_url("/p/beamshift/sessions/chat/12?subagent=7&sexp=I:88");
    assert_eq!(direct_skill.overlays.subagent_id, Some(7));
    assert_eq!(
        direct_skill.overlays.subagent_expanded_keys,
        vec![ExpandKey::SkillInjection(88)]
    );
    assert_eq!(
        direct_skill.to_url(),
        "/p/beamshift/sessions/chat/12?sexp=I:88&subagent=7"
    );

    let orphan = UrlState::parse_url("/p/beamshift/chat/58?sexp=I:88");
    assert_eq!(orphan.overlays.subagent_id, None);
    assert!(orphan.overlays.subagent_expanded_keys.is_empty());
    assert_eq!(orphan.to_url(), "/p/beamshift/chat/58");

    let board = UrlState::parse_url("/p/beamshift/board?subagent=7&sexp=I:88");
    assert_eq!(board.overlays.subagent_id, None);
    assert!(board.overlays.subagent_expanded_keys.is_empty());
    assert_eq!(board.to_url(), "/p/beamshift/board");

    let mut switching = reparsed;
    switching.overlays.set_subagent_id(Some(91));
    assert_eq!(switching.overlays.subagent_expanded_keys.len(), 2);

    switching.overlays.set_subagent_id(Some(92));
    assert_eq!(switching.overlays.subagent_id, Some(92));
    assert!(switching.overlays.subagent_expanded_keys.is_empty());
    assert_eq!(switching.to_url(), "/p/beamshift/chat/58?subagent=92");

    switching.overlays.subagent_expanded_keys = vec![ExpandKey::SkillInjection(505)];
    switching.overlays.set_subagent_id(None);
    assert_eq!(switching.overlays.subagent_id, None);
    assert!(switching.overlays.subagent_expanded_keys.is_empty());
    assert_eq!(switching.to_url(), "/p/beamshift/chat/58");

    let mut stage_leave = UrlState::parse_url("/p/beamshift/chat/58?subagent=91&sexp=I:404");
    stage_leave.enter_project_stage(String::from("beamshift"), Stage::Board);
    assert_eq!(stage_leave.overlays.subagent_id, None);
    assert!(stage_leave.overlays.subagent_expanded_keys.is_empty());
}

#[test]
fn code_review_expand_keys_and_activity_concern_round_trip_in_url() {
    let parsed =
        UrlState::parse_url("/p/beamshift/chat/58?activity=code_reviews&exp=K:19,RC:21,RO:19");
    assert_eq!(
        parsed.overlays.activity.open_concern,
        Some(ActivityConcern::CodeReviews)
    );
    assert_eq!(
        parsed.overlays.expanded_keys,
        vec![
            ExpandKey::CodeReviewSkipped(19),
            ExpandKey::CodeReviewClosed(21),
            ExpandKey::CodeReviewOpen(19),
        ]
    );
    assert_eq!(
        parsed.to_url(),
        "/p/beamshift/chat/58?activity=code_reviews&exp=K:19,RC:21,RO:19"
    );

    let legacy = UrlState::parse_url("/p/beamshift/chat/58?exp=R:19");
    assert_eq!(
        legacy.overlays.expanded_keys,
        vec![ExpandKey::CodeReviewOpen(19)]
    );
    assert_eq!(legacy.to_url(), "/p/beamshift/chat/58?exp=RO:19");
}

#[test]
fn subagent_invocation_expand_keys_round_trip_in_url() {
    let mut state = UrlState::parse_url("/p/beamshift/chat/58");
    state.overlays.subagent_id = Some(91);
    let keys = HashSet::from([
        ExpandKey::InvocationClosed(91),
        ExpandKey::InvocationRawJson(91),
        ExpandKey::InvocationDefaults(91),
    ]);
    state.overlays.subagent_expanded_keys = normalize_expanded_keys(&keys);

    let encoded = state.to_url();
    assert_eq!(
        encoded,
        "/p/beamshift/chat/58?sexp=IC:91,ID:91,IJ:91&subagent=91"
    );

    let reparsed = UrlState::parse_url(&encoded);
    assert_eq!(reparsed, state);
    assert_eq!(
        reparsed.overlays.subagent_expanded_keys,
        vec![
            ExpandKey::InvocationClosed(91),
            ExpandKey::InvocationDefaults(91),
            ExpandKey::InvocationRawJson(91),
        ]
    );
}
