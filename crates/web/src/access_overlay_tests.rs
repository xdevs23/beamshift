// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;

use beamshift_contracts::{EffectivePermissionsDto, HarnessId, MeResponse};

use super::tests::builtin_schema;
use super::{ResolvedAccess, WorkspaceTarget};
use crate::chat_role::ImportTargetKind;
use crate::url_state::{UrlImportOverlay, UrlState};

fn make_access(
    global_permission_ids: Vec<i64>,
    project_permission_ids: BTreeMap<String, Vec<i64>>,
) -> ResolvedAccess {
    ResolvedAccess::from_me(MeResponse {
        link_id: 1,
        label: None,
        role_id: 1,
        role_name: String::from("Custom"),
        effective: EffectivePermissionsDto {
            global_permission_ids,
            project_permission_ids,
        },
        schema: builtin_schema(),
    })
}

#[test]
fn host_shell_use_gates_tab_reading_and_home_terminal_route() {
    let with_home = make_access(vec![32], BTreeMap::new());
    assert!(with_home.can_host_shell_use());
    assert!(with_home.can_read_tabs());
    let home_url = UrlState::parse_path("/home-terminal/tab-home-1");
    assert_eq!(with_home.reconcile_url_for_access(&home_url, &[]), None);

    let without_home = make_access(vec![23], BTreeMap::new());
    assert!(!without_home.can_host_shell_use());
    assert!(!without_home.can_read_tabs());
    let reconciled = without_home.reconcile_url_for_access(&home_url, &[]);
    assert_eq!(
        reconciled.as_ref().map(|url| &url.target),
        Some(&WorkspaceTarget::None)
    );
}

#[test]
fn reconcile_overlays_strips_unauthorized_import_overlay_and_preserves_authorized()
-> Result<(), beamshift_contracts::InvalidHarnessId> {
    let cc = HarnessId::parse("cc")?;
    let pm_write_only = make_access(
        Vec::new(),
        BTreeMap::from([(String::from("proj-1"), vec![16])]),
    );
    let vm_use_only = make_access(
        Vec::new(),
        BTreeMap::from([(String::from("proj-1"), vec![12])]),
    );
    let pm_read_and_vm_read = make_access(
        Vec::new(),
        BTreeMap::from([(String::from("proj-1"), vec![11, 15])]),
    );
    let dashboard_and_both = make_access(
        vec![23],
        BTreeMap::from([(String::from("proj-1"), vec![12, 16])]),
    );

    let coding_import_url =
        UrlState::parse_url("/p/proj-1/sessions?import=1&import_h=cc&import_q=foo");
    let manager_import_url = UrlState::parse_url(
        "/p/proj-1/chat?import=1&import_target=manager&import_h=cc&import_q=foo",
    );

    assert_eq!(
        vm_use_only.reconcile_url_for_access(&coding_import_url, &[]),
        None
    );
    assert_eq!(
        pm_write_only.reconcile_url_for_access(&manager_import_url, &[]),
        None
    );

    let coding_on_pm_only = pm_write_only
        .reconcile_url_for_access(&coding_import_url, &[])
        .map(|u| u.overlays.import);
    assert_eq!(coding_on_pm_only, Some(None));

    let manager_on_vm_only = vm_use_only
        .reconcile_url_for_access(&manager_import_url, &[])
        .map(|u| u.overlays.import);
    assert_eq!(manager_on_vm_only, Some(None));

    let coding_on_read_only = pm_read_and_vm_read
        .reconcile_url_for_access(&coding_import_url, &[])
        .map(|u| u.overlays.import);
    assert_eq!(coding_on_read_only, Some(None));

    let manager_on_read_only = pm_read_and_vm_read
        .reconcile_url_for_access(&manager_import_url, &[])
        .map(|u| u.overlays.import);
    assert_eq!(manager_on_read_only, Some(None));

    let mut non_project_with_import = UrlState::parse_url("/");
    non_project_with_import.overlays.import = Some(UrlImportOverlay {
        target: ImportTargetKind::Coding,
        harness_filter: Some(cc),
        search_query: String::from("leak"),
    });
    let non_project_reconciled = dashboard_and_both
        .reconcile_url_for_access(&non_project_with_import, &[])
        .map(|u| u.overlays.import);
    assert_eq!(non_project_reconciled, Some(None));

    let cross_project_manager =
        UrlState::parse_url("/p/proj-1/sessions?import=1&import_target=manager&import_h=cc");
    let stripped_cross_target = vm_use_only
        .reconcile_url_for_access(&cross_project_manager, &[])
        .map(|u| u.overlays.import);
    assert_eq!(stripped_cross_target, Some(None));

    Ok(())
}
