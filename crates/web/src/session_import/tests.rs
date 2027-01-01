// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;

use beamshift_contracts::{
    EffectivePermissionsDto, HarnessConsentEntryDto, HarnessId, ImportedSessionOriginDto,
    InvalidHarnessId, MeResponse, TerminalSessionImportModeWire, TerminalSessionOriginWire,
    TerminalSessionSummaryDto,
};

use leptos::prelude::*;

use super::{SessionImportCtx, SessionImportState};
use crate::access::{AccessCtx, ResolvedAccess};
use crate::chat_role::{ChatSurfaceRole, ImportTargetKind};
use crate::session_import::logic::{
    ListPaneEmptyState, PrimaryImportCta, already_imported_banner_prefix, available_harness_tabs,
    can_resolved_access_import_target, filter_sessions, finite_f64_to_i64, format_import_toast,
    format_imported_origin_banner, format_relative_age, format_turn_count_header,
    group_sessions_by_recency, import_mode_hint, import_sheet_title,
    navigate_url_for_imported_chat, primary_import_cta, reconcile_harness_filter,
    resolve_effective_import_mode, resolve_list_pane_empty_state, session_display_title,
};
use crate::url_state::{ChatRouteTarget, Stage, UrlState};

fn make_session(
    harness: &str,
    label: &str,
    id: &str,
    title: Option<&str>,
    branch: Option<&str>,
    updated_at_ms: Option<i64>,
    imported_conversation_id: Option<i64>,
) -> Result<TerminalSessionSummaryDto, InvalidHarnessId> {
    Ok(TerminalSessionSummaryDto {
        harness: HarnessId::parse(harness)?,
        harness_label: label.to_owned(),
        session_id: id.to_owned(),
        title: title.map(str::to_owned),
        model: Some(String::from("model-1")),
        git_branch: branch.map(str::to_owned),
        cwd: Some(String::from("/repo")),
        updated_at_ms,
        turn_count: 8,
        origin: TerminalSessionOriginWire::HostStore,
        imported_conversation_id,
        resumed_in_other_kind: false,
        supports_fork: true,
    })
}

#[test]
fn groups_sessions_into_today_and_earlier_honestly() -> Result<(), InvalidHarnessId> {
    let start_of_today = 1_700_000_000_000_i64;
    let s1 = make_session(
        "agy",
        "AGY",
        "agy-1",
        Some("Recent task"),
        Some("main"),
        Some(start_of_today + 60_000),
        None,
    )?;
    let s2 = make_session(
        "pi",
        "Pi",
        "pi-1",
        Some("Old task"),
        Some("feat/wal"),
        Some(start_of_today - 60_000),
        None,
    )?;
    let s3 = make_session("cc", "CC", "cc-unknown-ts", Some("No ts"), None, None, None)?;
    let groups = group_sessions_by_recency(&[s1, s2, s3], start_of_today);
    assert_eq!(groups.today.len(), 1);
    assert_eq!(groups.today[0].session_id, "agy-1");
    assert_eq!(groups.earlier.len(), 2);
    assert_eq!(groups.earlier[0].session_id, "pi-1");
    assert_eq!(groups.earlier[1].session_id, "cc-unknown-ts");
    Ok(())
}

#[test]
fn filters_by_harness_id_and_resets_when_filtered_harness_disappears()
-> Result<(), InvalidHarnessId> {
    let cc = HarnessId::parse("cc")?;
    let agy = HarnessId::parse("agy")?;
    let pi = HarnessId::parse("pi")?;
    let s1 = make_session(
        "cc",
        "CC",
        "cc-81f02a4b",
        Some("Refactor CSS primitives"),
        Some("feat/design-system"),
        Some(1_000),
        None,
    )?;
    let s2 = make_session(
        "agy",
        "AGY",
        "agy-9b14c2e0",
        None,
        Some("feat/scoped-perms"),
        Some(2_000),
        None,
    )?;
    let all = [s1, s2];

    assert_eq!(filter_sessions(&all, Some(&cc), "").len(), 1);
    assert_eq!(filter_sessions(&all, None, "scoped-perms").len(), 1);
    assert_eq!(filter_sessions(&all, None, "cc-81f0").len(), 1);
    assert!(filter_sessions(&all, Some(&cc), "scoped-perms").is_empty());
    assert_eq!(session_display_title(&all[1]), "Untitled session");

    let registered = vec![HarnessConsentEntryDto {
        harness: cc.clone(),
        allowed: true,
        nonfree: false,
        display_name: String::from("Claude Code"),
        short_label: String::from("CC"),
        vendor: None,
        package_name: String::from("claude-code"),
        accent_css_var: String::from("--brand"),
        updated_at: None,
    }];
    let tabs = available_harness_tabs(&registered, &all);
    assert_eq!(tabs.len(), 2);
    assert_eq!(tabs[0].0, cc);
    assert_eq!(tabs[1].0, agy);
    assert_eq!(reconcile_harness_filter(Some(&cc), &tabs), Some(cc));
    assert_eq!(reconcile_harness_filter(Some(&pi), &tabs), None);
    Ok(())
}

#[test]
fn surfaces_scan_error_over_empty_state_and_formats_honest_turn_and_banner_labels()
-> Result<(), InvalidHarnessId> {
    assert_eq!(
        resolve_list_pane_empty_state(false, Some("Permission denied")),
        ListPaneEmptyState::ScanError(String::from("Permission denied"))
    );
    assert_eq!(
        resolve_list_pane_empty_state(true, Some("Permission denied")),
        ListPaneEmptyState::ScanError(String::from("Permission denied"))
    );
    assert_eq!(
        resolve_list_pane_empty_state(true, None),
        ListPaneEmptyState::Loading
    );
    assert_eq!(
        resolve_list_pane_empty_state(false, None),
        ListPaneEmptyState::Empty
    );

    assert_eq!(format_turn_count_header(1, false), "1 recent turn");
    assert_eq!(format_turn_count_header(12, false), "12 recent turns");
    assert_eq!(format_turn_count_header(40, true), "40+ recent turns");

    let truncated_origin = ImportedSessionOriginDto {
        harness: HarnessId::parse("cc")?,
        harness_label: String::from("Claude Code"),
        source_session_id: String::from("cc-81f02a4b"),
        mode: TerminalSessionImportModeWire::Resume,
        history_truncated: true,
        imported_turn_count: 40,
    };
    assert_eq!(
        format_imported_origin_banner(&truncated_origin),
        "Imported from Claude Code · cc-81f02a4b · Showing recent 40 turns · full context resumes in harness"
    );

    let full_origin = ImportedSessionOriginDto {
        history_truncated: false,
        imported_turn_count: 6,
        ..truncated_origin
    };
    assert_eq!(
        format_imported_origin_banner(&full_origin),
        "Imported from Claude Code · cc-81f02a4b"
    );
    assert_eq!(
        finite_f64_to_i64(1_797_843_600_000.0),
        Some(1_797_843_600_000)
    );
    assert_eq!(finite_f64_to_i64(-42.0), Some(-42));
    assert_eq!(finite_f64_to_i64(f64::NAN), None);
    Ok(())
}

#[test]
fn computes_already_imported_cta_other_kind_fork_fallback_and_hints() -> Result<(), InvalidHarnessId>
{
    let fresh = make_session("cc", "CC", "cc-1", Some("Fresh"), None, Some(1_000), None)?;
    let imported = make_session(
        "cc",
        "CC",
        "cc-2",
        Some("Imported"),
        None,
        Some(1_000),
        Some(34),
    )?;
    let mut other_kind_forkable = fresh.clone();
    other_kind_forkable.resumed_in_other_kind = true;
    let mut other_kind_unforkable = other_kind_forkable.clone();
    other_kind_unforkable.supports_fork = false;

    assert_eq!(
        primary_import_cta(&fresh, TerminalSessionImportModeWire::Resume, false),
        PrimaryImportCta::ImportAndResume
    );
    assert_eq!(
        primary_import_cta(&fresh, TerminalSessionImportModeWire::Fork, false),
        PrimaryImportCta::ForkAndResume
    );
    assert_eq!(
        primary_import_cta(&imported, TerminalSessionImportModeWire::Resume, false),
        PrimaryImportCta::OpenExisting {
            conversation_id: 34
        }
    );
    assert_eq!(
        primary_import_cta(&imported, TerminalSessionImportModeWire::Resume, false).label(),
        "Open chat #34"
    );
    assert_eq!(
        primary_import_cta(
            &other_kind_forkable,
            TerminalSessionImportModeWire::Resume,
            false
        ),
        PrimaryImportCta::ForkAndResume
    );
    assert_eq!(
        primary_import_cta(
            &other_kind_unforkable,
            TerminalSessionImportModeWire::Resume,
            false
        ),
        PrimaryImportCta::Unavailable
    );
    assert_eq!(
        resolve_effective_import_mode(true, true, TerminalSessionImportModeWire::Resume),
        Some(TerminalSessionImportModeWire::Fork)
    );
    assert_eq!(
        resolve_effective_import_mode(true, false, TerminalSessionImportModeWire::Resume),
        None
    );
    assert_eq!(
        primary_import_cta(&fresh, TerminalSessionImportModeWire::Resume, true),
        PrimaryImportCta::Importing
    );

    assert!(!import_mode_hint(TerminalSessionImportModeWire::Fork).contains(';'));
    assert!(!import_mode_hint(TerminalSessionImportModeWire::Resume).contains(';'));
    assert_eq!(
        format_relative_age(Some(1_000), 1_000 + 120_000).as_deref(),
        Some("2m")
    );
    assert_eq!(format_relative_age(None, 1_000), None);
    Ok(())
}

#[test]
fn routes_imported_chat_to_manager_or_sessions_and_gates_access_by_target_kind() {
    let mut manager_url = UrlState::parse_url("/p/proj-1/chat/3?import=1&import_target=manager");
    navigate_url_for_imported_chat(
        &mut manager_url,
        ImportTargetKind::Manager,
        String::from("proj-1"),
        42,
    );
    assert_eq!(manager_url.stage(), Stage::Manager);
    assert_eq!(
        manager_url.chat_route_target(ChatSurfaceRole::Manager),
        Some(ChatRouteTarget::Selected(42))
    );
    assert_eq!(manager_url.pathname(), "/p/proj-1/chat/42");

    let mut coding_url = UrlState::parse_url("/p/proj-1/sessions/chat/3?import=1");
    navigate_url_for_imported_chat(
        &mut coding_url,
        ImportTargetKind::Coding,
        String::from("proj-1"),
        99,
    );
    assert_eq!(coding_url.stage(), Stage::Sessions);
    assert_eq!(
        coding_url.chat_route_target(ChatSurfaceRole::CodingSession),
        Some(ChatRouteTarget::Selected(99))
    );
    assert_eq!(coding_url.pathname(), "/p/proj-1/sessions/chat/99");

    assert_eq!(
        import_sheet_title(ImportTargetKind::Manager),
        "Import into Project Manager"
    );
    assert_eq!(
        import_sheet_title(ImportTargetKind::Coding),
        "Import session"
    );
    assert!(already_imported_banner_prefix(ImportTargetKind::Manager).contains("Project Manager"));
    assert!(
        format_import_toast(
            ImportTargetKind::Manager,
            TerminalSessionImportModeWire::Resume,
            42
        )
        .contains("Project Manager chat #42")
    );

    let schema = crate::access::tests::builtin_schema();
    let find_perm = |ns_name: &str, perm_name: &str| {
        let ns_id = schema
            .namespaces
            .iter()
            .find(|ns| ns.parent_id == Some(2) && ns.name == ns_name)
            .map(|ns| ns.id)?;
        schema
            .permissions
            .iter()
            .find(|p| p.namespace_id == ns_id && p.name == perm_name)
            .map(|p| p.id)
    };
    let Some((pm_id, vm_id)) = find_perm("manager", "write").zip(find_perm("vm", "use")) else {
        panic!("expected project manager write and vm use permissions in builtin schema");
    };

    let pm_only = ResolvedAccess::from_me(MeResponse {
        link_id: 1,
        label: None,
        role_id: 2,
        role_name: String::from("PM Only"),
        effective: EffectivePermissionsDto {
            global_permission_ids: Vec::new(),
            project_permission_ids: BTreeMap::from([(String::from("proj-1"), vec![pm_id])]),
        },
        schema: schema.clone(),
    });
    assert!(can_resolved_access_import_target(
        &pm_only,
        "proj-1",
        ImportTargetKind::Manager
    ));
    assert!(!can_resolved_access_import_target(
        &pm_only,
        "proj-1",
        ImportTargetKind::Coding
    ));

    let vm_only = ResolvedAccess::from_me(MeResponse {
        link_id: 2,
        label: None,
        role_id: 3,
        role_name: String::from("VM Only"),
        effective: EffectivePermissionsDto {
            global_permission_ids: Vec::new(),
            project_permission_ids: BTreeMap::from([(String::from("proj-1"), vec![vm_id])]),
        },
        schema,
    });
    assert!(can_resolved_access_import_target(
        &vm_only,
        "proj-1",
        ImportTargetKind::Coding
    ));
    assert!(!can_resolved_access_import_target(
        &vm_only,
        "proj-1",
        ImportTargetKind::Manager
    ));
}

#[test]
fn is_open_fails_closed_without_access_ctx_and_explicit_open_clears_denied_url_filters()
-> Result<(), InvalidHarnessId> {
    let cc = HarnessId::parse("cc")?;
    let schema = crate::access::tests::builtin_schema();

    let no_ctx_owner = Owner::new();
    no_ctx_owner.with(|| {
        let (url_state, set_url_state) = signal(UrlState::parse_url(
            "/p/proj-1/sessions?import=1&import_h=cc&import_q=foo",
        ));
        let (_ledger_rev, set_ledger_rev) = signal(0_u64);
        let project_id = Memo::new(move |_| url_state.with(|u| u.project_id().map(str::to_owned)));
        let ctx = SessionImportCtx::new(
            project_id,
            url_state,
            set_url_state,
            set_ledger_rev,
            Callback::new(|_: (String, bool)| {}),
            Callback::new(|()| {}),
        );
        let state = SessionImportState::new(ctx);
        assert!(
            !state.is_open.get_untracked(),
            "import sheet must fail closed when AccessCtx is missing"
        );
    });

    let owner = Owner::new();
    owner.with(|| {
        let (_access_rev, set_access_rev) = signal(0_u64);
        let access_ctx = AccessCtx::new(set_access_rev);
        access_ctx.apply_resolved(ResolvedAccess::from_me(MeResponse {
            link_id: 2,
            label: None,
            role_id: 3,
            role_name: String::from("VM Only"),
            effective: EffectivePermissionsDto {
                global_permission_ids: Vec::new(),
                project_permission_ids: BTreeMap::from([(String::from("proj-1"), vec![12])]),
            },
            schema,
        }));
        provide_context(access_ctx);

        let (url_state, set_url_state) = signal(UrlState::parse_url(
            "/p/proj-1/sessions?import=1&import_target=manager&import_h=cc&import_q=foo",
        ));
        let (_ledger_rev, set_ledger_rev) = signal(0_u64);
        let project_id = Memo::new(move |_| url_state.with(|u| u.project_id().map(str::to_owned)));
        let ctx = SessionImportCtx::new(
            project_id,
            url_state,
            set_url_state,
            set_ledger_rev,
            Callback::new(|_: (String, bool)| {}),
            Callback::new(|()| {}),
        );
        let state = SessionImportState::new(ctx);

        assert_eq!(ctx.target.get_untracked(), ImportTargetKind::Manager);
        assert_eq!(ctx.harness_filter.get_untracked(), Some(cc));
        assert_eq!(ctx.search_query.get_untracked(), "foo");
        assert!(ctx.initial_url_open.get_value());
        assert!(
            !state.is_open.get_untracked(),
            "denied manager import link must not open for VM-only user"
        );

        ctx.open_sheet_for(ImportTargetKind::Coding);

        assert_eq!(ctx.target.get_untracked(), ImportTargetKind::Coding);
        assert!(state.is_open.get_untracked());
        assert!(!ctx.initial_url_open.get_value());
        assert_eq!(ctx.harness_filter.get_untracked(), None);
        assert_eq!(ctx.search_query.get_untracked(), "");
    });
    Ok(())
}
