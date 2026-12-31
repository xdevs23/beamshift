// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;

use crate::namespace::NamespaceId;
use crate::project::ProjectId;

use super::{
    ALL_PERMISSION_LEDGERS, AccessLinkId, AccessLinkStatus, AccessParseError, AccessibleProjects,
    AuthSessionId, LedgerEventType, PERMISSION_IMPLICATIONS, PERMISSION_NAMESPACE_DECLS,
    Permission, PermissionId, PermissionLedgerEvent, PermissionLedgerKind, PermissionRegistry,
    PermissionRegistryError, PermissionScope, PermissionScopeError, PermissionSpec,
    PermissionTargetKind, RoleId, SessionTokenHash, fold_role_permissions,
};

#[test]
fn builtin_permission_registry_is_complete_unique_and_consistent()
-> Result<(), Box<dyn std::error::Error>> {
    let registry = PermissionRegistry::build_builtin()?;
    assert_eq!(registry.namespaces().len(), 20);
    assert_eq!(registry.specs().len(), 32);
    assert_eq!(Permission::ALL.len(), 32);
    assert_eq!(registry.implications().len(), 21);
    assert_eq!(
        registry.canonical_name(Permission::HostNetworkRead),
        Some("host.network.read")
    );
    assert_eq!(
        registry.canonical_name(Permission::HostVmsStop),
        Some("host.vms.stop")
    );
    assert_eq!(
        registry.canonical_name(Permission::HostShellUse),
        Some("host.shell.use")
    );
    assert!(
        registry
            .root_permissions()
            .contains(&Permission::HostNetworkRead)
    );
    assert!(
        registry
            .root_permissions()
            .contains(&Permission::HostVmsStop)
    );
    assert!(
        registry
            .root_permissions()
            .contains(&Permission::HostShellUse)
    );
    assert_eq!(
        ALL_PERMISSION_LEDGERS,
        &[PermissionLedgerKind::Role, PermissionLedgerKind::Project]
    );

    let mut seen_ids = BTreeSet::new();
    let mut seen_names = BTreeSet::new();
    for &perm in Permission::ALL {
        assert!(seen_ids.insert(perm.id()));
        assert!(seen_names.insert((perm.namespace_id(), perm.name())));
        assert_eq!(Permission::from_id(perm.id()), Some(perm));
        let namespace_path = registry
            .namespaces()
            .canonical_path(perm.namespace_id())
            .ok_or("expected namespace path")?;
        let expected_canonical = format!("{namespace_path}.{}", perm.name());
        assert_eq!(perm.to_string(), expected_canonical);
        assert_eq!(
            registry.canonical_name(perm),
            Some(expected_canonical.as_str())
        );
        assert_eq!(
            registry.resolve_canonical_name(&expected_canonical),
            Some(perm)
        );
        assert!(registry.namespaces().get(perm.namespace_id()).is_some());
        assert_eq!(registry.spec(perm), Some(perm.spec()));
    }

    assert_eq!(
        registry.direct_implications(Permission::ProjectBoardWrite),
        &[Permission::ProjectBoardRead]
    );
    assert_eq!(
        registry.direct_implications(Permission::ProjectBoardDecide),
        &[Permission::ProjectBoardWrite]
    );
    assert_eq!(
        registry.transitive_implications(Permission::ProjectBoardDecide),
        &[
            Permission::ProjectRead,
            Permission::ProjectBoardRead,
            Permission::ProjectBoardWrite,
        ]
    );
    assert_eq!(
        registry.direct_implications(Permission::AccessLinksWrite),
        &[Permission::AccessRolesRead, Permission::AccessLinksRead]
    );
    assert_eq!(
        registry.transitive_implications(Permission::ProjectBoardWrite),
        &[Permission::ProjectRead, Permission::ProjectBoardRead]
    );
    assert_eq!(
        registry.transitive_implications(Permission::ProjectsRead),
        &[Permission::ProjectRead]
    );
    assert_eq!(
        registry.transitive_implications(Permission::HostCommandsDecide),
        &[Permission::HostCommandsRead]
    );
    Ok(())
}

#[test]
fn registry_rejects_cycles_target_widening_and_malformed_declarations()
-> Result<(), Box<dyn std::error::Error>> {
    let all_specs: Vec<PermissionSpec> = Permission::ALL
        .iter()
        .copied()
        .map(Permission::spec)
        .collect();

    let mut widening_edges = PERMISSION_IMPLICATIONS.to_vec();
    widening_edges.push((Permission::ProjectRead, Permission::ProjectsRead));
    assert_eq!(
        PermissionRegistry::build(PERMISSION_NAMESPACE_DECLS, &all_specs, &widening_edges),
        Err(PermissionRegistryError::TargetWidening {
            from: Permission::ProjectRead,
            implies: Permission::ProjectsRead,
        })
    );

    let mut direct_cycle = PERMISSION_IMPLICATIONS.to_vec();
    direct_cycle.push((Permission::ProjectRead, Permission::ProjectBoardWrite));
    assert!(matches!(
        PermissionRegistry::build(PERMISSION_NAMESPACE_DECLS, &all_specs, &direct_cycle),
        Err(PermissionRegistryError::CycleDetected { .. })
    ));

    let two_node_cycle = &[
        (Permission::HostCommandsRead, Permission::HostCommandsDecide),
        (Permission::HostCommandsDecide, Permission::HostCommandsRead),
    ];
    assert!(matches!(
        PermissionRegistry::build(PERMISSION_NAMESPACE_DECLS, &all_specs, two_node_cycle),
        Err(PermissionRegistryError::CycleDetected { .. })
    ));

    assert_eq!(
        PermissionRegistry::build(
            PERMISSION_NAMESPACE_DECLS,
            &all_specs,
            &[(Permission::ProjectRead, Permission::ProjectRead)],
        ),
        Err(PermissionRegistryError::SelfImplication {
            permission: Permission::ProjectRead,
        })
    );

    assert_eq!(
        PermissionRegistry::build(
            PERMISSION_NAMESPACE_DECLS,
            &all_specs,
            &[
                (Permission::HostFsMkdir, Permission::HostFsBrowse),
                (Permission::HostFsMkdir, Permission::HostFsBrowse),
            ],
        ),
        Err(PermissionRegistryError::DuplicateImplication {
            from: Permission::HostFsMkdir,
            implies: Permission::HostFsBrowse,
        })
    );

    let duplicate_id = &[
        Permission::ProjectsRead.spec(),
        PermissionSpec {
            id: Permission::ProjectsRead.id(),
            ..Permission::ProjectsCreate.spec()
        },
    ];
    assert_eq!(
        PermissionRegistry::build(PERMISSION_NAMESPACE_DECLS, duplicate_id, &[]),
        Err(PermissionRegistryError::DuplicatePermissionId {
            id: Permission::ProjectsRead.id(),
        })
    );

    let missing_ns = &[PermissionSpec {
        namespace_id: NamespaceId::new(999)?,
        ..Permission::ProjectsRead.spec()
    }];
    assert_eq!(
        PermissionRegistry::build(PERMISSION_NAMESPACE_DECLS, missing_ns, &[]),
        Err(PermissionRegistryError::MissingNamespace {
            permission: Permission::ProjectsRead,
            namespace_id: NamespaceId::new(999)?,
        })
    );

    Ok(())
}

#[test]
fn fold_enforces_strict_target_narrowing_across_projects() -> Result<(), Box<dyn std::error::Error>>
{
    let registry = PermissionRegistry::build_builtin()?;
    let p1 = ProjectId::new("proj-1");
    let p2 = ProjectId::new("proj-2");

    let effective = fold_role_permissions(
        &registry,
        [PermissionLedgerEvent {
            permission: Permission::ProjectBoardWrite,
            scope: PermissionScope::Project(p1.clone()),
            event_type: LedgerEventType::Granted,
        }],
    )?;

    assert!(effective.effective_global_permissions().is_empty());
    assert!(effective.explicit_global_grants().is_empty());
    assert!(!effective.allows_untargeted(Permission::ProjectsRead));
    assert!(!effective.allows_untargeted(Permission::ProjectRead));

    assert!(effective.allows_project(Permission::ProjectBoardWrite, &p1));
    assert!(effective.allows_project(Permission::ProjectBoardRead, &p1));
    assert!(effective.allows_project(Permission::ProjectRead, &p1));
    assert!(!effective.allows_project(Permission::ProjectUpdate, &p1));
    assert!(!effective.allows_project(Permission::ProjectBoardDecide, &p1));

    assert!(!effective.allows_project(Permission::ProjectBoardWrite, &p2));
    assert!(!effective.allows_project(Permission::ProjectBoardRead, &p2));
    assert!(!effective.allows_project(Permission::ProjectRead, &p2));

    assert!(effective.allows_any_project(Permission::ProjectBoardWrite));
    assert!(effective.allows_any_project(Permission::ProjectBoardRead));
    assert!(effective.allows_any_project(Permission::ProjectRead));
    assert!(!effective.allows_any_project(Permission::ProjectUpdate));
    assert!(!effective.allows_any_project(Permission::ProjectsRead));

    let expected_p1_set = BTreeSet::from([
        Permission::ProjectRead,
        Permission::ProjectBoardRead,
        Permission::ProjectBoardWrite,
    ]);
    assert_eq!(
        effective.effective_project_permissions(&p1),
        expected_p1_set
    );
    assert!(effective.effective_project_permissions(&p2).is_empty());

    let accessible = effective.accessible_project_ids(Permission::ProjectRead);
    assert_eq!(
        accessible,
        AccessibleProjects::Specific(BTreeSet::from([p1.clone()]))
    );
    assert!(accessible.allows(&p1));
    assert!(!accessible.allows(&p2));
    assert_eq!(
        effective.accessible_project_ids(Permission::ProjectsRead),
        AccessibleProjects::Specific(BTreeSet::new())
    );
    Ok(())
}

#[test]
fn fold_applies_untargeted_implications_and_last_event_wins_revocations()
-> Result<(), Box<dyn std::error::Error>> {
    let registry = PermissionRegistry::build_builtin()?;
    let p1 = ProjectId::new("proj-1");
    let p2 = ProjectId::new("proj-2");

    let effective = fold_role_permissions(
        &registry,
        [
            PermissionLedgerEvent {
                permission: Permission::ProjectsRead,
                scope: PermissionScope::Global,
                event_type: LedgerEventType::Granted,
            },
            PermissionLedgerEvent {
                permission: Permission::ProjectVmUse,
                scope: PermissionScope::Project(p1.clone()),
                event_type: LedgerEventType::Granted,
            },
            PermissionLedgerEvent {
                permission: Permission::HostCommandsDecide,
                scope: PermissionScope::Global,
                event_type: LedgerEventType::Granted,
            },
            PermissionLedgerEvent {
                permission: Permission::HostCommandsDecide,
                scope: PermissionScope::Global,
                event_type: LedgerEventType::Revoked,
            },
            PermissionLedgerEvent {
                permission: Permission::ProjectVmUse,
                scope: PermissionScope::Project(p1.clone()),
                event_type: LedgerEventType::Revoked,
            },
            PermissionLedgerEvent {
                permission: Permission::ProjectFilesShare,
                scope: PermissionScope::Project(p2.clone()),
                event_type: LedgerEventType::Granted,
            },
        ],
    )?;

    assert!(effective.allows_untargeted(Permission::ProjectsRead));
    assert!(!effective.allows_untargeted(Permission::HostCommandsDecide));
    assert!(!effective.allows_untargeted(Permission::HostCommandsRead));

    assert!(effective.allows_project(Permission::ProjectRead, &p1));
    assert!(effective.allows_project(Permission::ProjectRead, &p2));
    assert_eq!(
        effective.accessible_project_ids(Permission::ProjectRead),
        AccessibleProjects::All
    );
    assert!(
        effective
            .accessible_project_ids(Permission::ProjectRead)
            .allows(&p1)
    );
    assert!(!effective.allows_project(Permission::ProjectVmUse, &p1));
    assert!(!effective.allows_project(Permission::ProjectVmRead, &p1));
    assert!(!effective.explicit_project_grants().contains_key(&p1));

    assert!(effective.allows_project(Permission::ProjectFilesShare, &p2));
    assert!(effective.allows_project(Permission::ProjectFilesRead, &p2));
    assert!(!effective.allows_project(Permission::ProjectFilesRead, &p1));
    assert_eq!(
        effective.effective_project_permissions(&p1),
        BTreeSet::from([Permission::ProjectRead])
    );
    assert_eq!(
        effective.effective_project_permissions(&p2),
        BTreeSet::from([
            Permission::ProjectRead,
            Permission::ProjectFilesRead,
            Permission::ProjectFilesShare,
        ])
    );

    let invalid_scope = fold_role_permissions(
        &registry,
        [PermissionLedgerEvent {
            permission: Permission::ProjectsRead,
            scope: PermissionScope::Project(p1),
            event_type: LedgerEventType::Granted,
        }],
    );
    assert_eq!(
        invalid_scope,
        Err(PermissionScopeError::UntargetedPermissionInTargetScope {
            permission: Permission::ProjectsRead,
            target_kind: PermissionTargetKind::Project,
        })
    );
    Ok(())
}

#[test]
fn seeded_owner_grants_cover_every_permission_via_standard_fold()
-> Result<(), Box<dyn std::error::Error>> {
    let registry = PermissionRegistry::build_builtin()?;
    let implied_targets: BTreeSet<Permission> = PERMISSION_IMPLICATIONS
        .iter()
        .map(|&(_, target)| target)
        .collect();
    let expected_roots: Vec<Permission> = Permission::ALL
        .iter()
        .copied()
        .filter(|perm| !implied_targets.contains(perm))
        .collect();
    assert_eq!(registry.root_permissions(), expected_roots.as_slice());

    let events = registry
        .root_permissions()
        .iter()
        .copied()
        .map(|permission| PermissionLedgerEvent {
            permission,
            scope: PermissionScope::Global,
            event_type: LedgerEventType::Granted,
        });
    let owner_effective = fold_role_permissions(&registry, events)?;
    let arbitrary_project = ProjectId::new("any-project-id");

    assert_eq!(
        owner_effective.effective_global_permissions().len(),
        Permission::ALL.len()
    );
    for &perm in Permission::ALL {
        match perm.target_kind() {
            None => {
                assert!(
                    owner_effective.allows_untargeted(perm),
                    "owner should allow untargeted permission {perm}"
                );
            }
            Some(PermissionTargetKind::Project) => {
                assert!(
                    owner_effective.allows_project(perm, &arbitrary_project),
                    "owner should allow project permission {perm}"
                );
                assert!(owner_effective.allows_any_project(perm));
                assert_eq!(
                    owner_effective.accessible_project_ids(perm),
                    AccessibleProjects::All
                );
            }
        }
    }
    Ok(())
}

#[test]
fn ids_status_derivation_and_redaction_behave_deterministically() {
    assert_eq!(
        PermissionId::new(0),
        Err(AccessParseError::InvalidId {
            entity: "permission",
            raw: 0,
        })
    );
    assert_eq!(
        RoleId::new(-1),
        Err(AccessParseError::InvalidId {
            entity: "role",
            raw: -1,
        })
    );
    assert_eq!(
        AccessLinkId::new(0),
        Err(AccessParseError::InvalidId {
            entity: "access link",
            raw: 0,
        })
    );
    assert_eq!(
        AuthSessionId::new(-9),
        Err(AccessParseError::InvalidId {
            entity: "auth session",
            raw: -9,
        })
    );

    assert_eq!(
        AccessLinkStatus::derive(true, Some(1000), None, None, 500),
        AccessLinkStatus::Active
    );
    assert_eq!(
        AccessLinkStatus::derive(true, Some(1000), Some(600), None, 2000),
        AccessLinkStatus::Used
    );
    assert_eq!(
        AccessLinkStatus::derive(true, Some(1000), None, None, 1000),
        AccessLinkStatus::Expired
    );
    assert_eq!(
        AccessLinkStatus::derive(true, Some(1000), Some(600), Some(700), 800),
        AccessLinkStatus::Revoked
    );
    assert_eq!(
        AccessLinkStatus::derive(false, None, Some(600), None, 2000),
        AccessLinkStatus::Active
    );
    assert_eq!(
        AccessLinkStatus::derive(false, Some(1000), Some(600), None, 1000),
        AccessLinkStatus::Expired
    );

    let hash = SessionTokenHash::new("sha256:deadbeef");
    assert_eq!(format!("{hash}"), "[REDACTED]");
    assert_eq!(format!("{hash:?}"), "SessionTokenHash([REDACTED])");
    assert_eq!(hash.as_str(), "sha256:deadbeef");
}

#[test]
fn effective_permissions_superset_and_scope_checks_prevent_escalation()
-> Result<(), Box<dyn std::error::Error>> {
    let registry = PermissionRegistry::build_builtin()?;
    let p1 = ProjectId::new("proj-1");
    let p2 = ProjectId::new("proj-2");

    let empty = fold_role_permissions(&registry, [])?;
    let links_admin = fold_role_permissions(
        &registry,
        [PermissionLedgerEvent {
            permission: Permission::AccessLinksWrite,
            scope: PermissionScope::Global,
            event_type: LedgerEventType::Granted,
        }],
    )?;
    let global_board_writer = fold_role_permissions(
        &registry,
        [PermissionLedgerEvent {
            permission: Permission::ProjectBoardWrite,
            scope: PermissionScope::Global,
            event_type: LedgerEventType::Granted,
        }],
    )?;
    let p1_board_writer = fold_role_permissions(
        &registry,
        [PermissionLedgerEvent {
            permission: Permission::ProjectBoardWrite,
            scope: PermissionScope::Project(p1.clone()),
            event_type: LedgerEventType::Granted,
        }],
    )?;
    let p1_board_reader = fold_role_permissions(
        &registry,
        [PermissionLedgerEvent {
            permission: Permission::ProjectBoardRead,
            scope: PermissionScope::Project(p1.clone()),
            event_type: LedgerEventType::Granted,
        }],
    )?;
    let p2_board_reader = fold_role_permissions(
        &registry,
        [PermissionLedgerEvent {
            permission: Permission::ProjectBoardRead,
            scope: PermissionScope::Project(p2.clone()),
            event_type: LedgerEventType::Granted,
        }],
    )?;

    assert!(empty.is_superset_of(&empty));
    assert!(links_admin.is_superset_of(&empty));
    assert!(!empty.is_superset_of(&links_admin));
    assert!(global_board_writer.is_superset_of(&p1_board_writer));
    assert!(global_board_writer.is_superset_of(&p2_board_reader));
    assert!(!p1_board_writer.is_superset_of(&global_board_writer));
    assert!(p1_board_writer.is_superset_of(&p1_board_reader));
    assert!(!p1_board_reader.is_superset_of(&p1_board_writer));
    assert!(!p1_board_writer.is_superset_of(&p2_board_reader));

    assert!(links_admin.allows_scope(Permission::AccessLinksRead, &PermissionScope::Global));
    assert!(links_admin.allows_scope(Permission::AccessRolesRead, &PermissionScope::Global));
    assert!(!links_admin.allows_scope(Permission::AccessRolesWrite, &PermissionScope::Global));
    assert!(
        global_board_writer.allows_scope(Permission::ProjectBoardRead, &PermissionScope::Global)
    );
    assert!(global_board_writer.allows_scope(
        Permission::ProjectBoardRead,
        &PermissionScope::Project(p2.clone())
    ));
    assert!(!p1_board_writer.allows_scope(Permission::ProjectBoardWrite, &PermissionScope::Global));
    assert!(
        p1_board_writer.allows_scope(Permission::ProjectBoardRead, &PermissionScope::Project(p1))
    );
    assert!(
        !p1_board_writer.allows_scope(Permission::ProjectBoardRead, &PermissionScope::Project(p2))
    );
    Ok(())
}
