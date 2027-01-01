// SPDX-License-Identifier: AGPL-3.0-only

#[path = "terminal_import_pm_transfer_tests.rs"]
mod transfer_tests;

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use beamshift_contracts::{
    ConversationKindWire, HarnessId, ImportTerminalSessionRequest, TerminalSessionImportModeWire,
};
use beamshift_core::access::{
    AccessLinkId, AccessStore, AppendPermissionEventSpec, AuthSessionId, LedgerEventType,
    Permission, PermissionScope, ResolvedAuthSession,
};
use beamshift_core::ledger::{BlockPayload, ConversationId, ConversationKind, LedgerStore};
use beamshift_core::project::ProjectId;

use super::tests::{
    import_terminal_session_with_env, list_terminal_imports_with_env,
    preview_terminal_import_with_env, setup_two_project_import_fixture,
};
use super::{
    ListTerminalImportsQuery, PreviewTerminalImportQuery, authorize_import_kind,
    import_terminal_session, list_terminal_imports, preview_terminal_import,
};
use crate::api::tests::ApiTestError;
use crate::auth::AuthenticatedSession;
use crate::manager_runner::static_system_prompt_block_for_kind;

fn build_session_with_grants(
    store: &beamshift_store::SqliteStore,
    role_name: &str,
    grants: &[(Permission, PermissionScope)],
) -> Result<AuthenticatedSession, ApiTestError> {
    let role = store.create_role(role_name)?;
    for (permission, scope) in grants {
        let entry = store.append_permission_event(&AppendPermissionEventSpec {
            role_id: role.id,
            scope: scope.clone(),
            permission: *permission,
            event_type: LedgerEventType::Granted,
            actor_link_id: None,
        })?;
        assert_eq!(entry.role_id, role.id);
    }
    let permissions = store.effective_role_permissions(role.id)?.ok_or_else(|| {
        ApiTestError::Store(beamshift_store::StoreError::ProjectNotFound {
            id: String::from("missing-role-permissions"),
        })
    })?;
    let session_id = AuthSessionId::new(1).map_err(|err| {
        ApiTestError::Store(beamshift_store::StoreError::ProjectNotFound {
            id: err.to_string(),
        })
    })?;
    let link_id = AccessLinkId::new(1).map_err(|err| {
        ApiTestError::Store(beamshift_store::StoreError::ProjectNotFound {
            id: err.to_string(),
        })
    })?;
    Ok(AuthenticatedSession {
        session: ResolvedAuthSession {
            session_id,
            link_id,
            link_label: None,
            role_id: role.id,
            role_name: role_name.to_owned(),
            expires_at: i64::MAX,
            link_expires_at: None,
        },
        permissions,
    })
}

fn make_import_request(
    harness: &HarnessId,
    mode: TerminalSessionImportModeWire,
    kind: Option<ConversationKindWire>,
    worktree_id: Option<&str>,
) -> ImportTerminalSessionRequest {
    ImportTerminalSessionRequest {
        harness: harness.clone(),
        session_id: String::from("cc-alpha"),
        mode,
        worktree_id: worktree_id.map(str::to_owned),
        kind,
    }
}

#[tokio::test]
async fn manager_import_uses_manager_prompt_and_skips_coding_checkout() -> Result<(), ApiTestError>
{
    let (fixture, alpha_id, env) = setup_two_project_import_fixture("bs-ti-pm-prompt").await?;
    let cc = HarnessId::parse("cc")?;

    let (status, Json(imported)) = import_terminal_session_with_env(
        &fixture.context,
        alpha_id.clone(),
        make_import_request(
            &cc,
            TerminalSessionImportModeWire::Resume,
            Some(ConversationKindWire::Manager),
            Some("ignored-for-manager"),
        ),
        env.clone(),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(imported.kind, Some(ConversationKindWire::Manager));

    let pm_conv_id = ConversationId::new(imported.conversation_id);
    let conv = fixture
        .context
        .store
        .get_conversation(pm_conv_id)?
        .ok_or_else(|| {
            ApiTestError::Store(beamshift_store::StoreError::ProjectNotFound {
                id: String::from("missing-pm-conv"),
            })
        })?;
    assert_eq!(conv.kind, ConversationKind::Manager);
    assert_eq!(conv.worktree_id, None);
    assert!(!conv.in_tree);

    let blocks = fixture.context.store.list_blocks(pm_conv_id)?;
    let expected_prompt =
        match static_system_prompt_block_for_kind(ConversationKind::Manager).payload {
            BlockPayload::SystemPrompt { content } => content,
            _ => String::new(),
        };
    assert!(!expected_prompt.is_empty());
    assert!(blocks.iter().any(|block| matches!(
        &block.payload,
        BlockPayload::SystemPrompt { content } if *content == expected_prompt
    )));

    let (idempotent_status, Json(reused)) = import_terminal_session_with_env(
        &fixture.context,
        alpha_id,
        make_import_request(
            &cc,
            TerminalSessionImportModeWire::Resume,
            Some(ConversationKindWire::Manager),
            None,
        ),
        env,
    )
    .await?;
    assert_eq!(idempotent_status, StatusCode::OK);
    assert_eq!(reused.conversation_id, imported.conversation_id);

    fixture.shutdown_context().await;
    Ok(())
}

#[tokio::test]
async fn manager_import_isolates_listing_rejects_cross_kind_resume_and_allows_fork()
-> Result<(), ApiTestError> {
    let (fixture, alpha_id, env) = setup_two_project_import_fixture("bs-ti-pm-cross").await?;
    let cc = HarnessId::parse("cc")?;

    let (_, Json(imported)) = import_terminal_session_with_env(
        &fixture.context,
        alpha_id.clone(),
        make_import_request(
            &cc,
            TerminalSessionImportModeWire::Resume,
            Some(ConversationKindWire::Manager),
            None,
        ),
        env.clone(),
    )
    .await?;

    let pm_list = list_terminal_imports_with_env(
        &fixture.context,
        alpha_id.clone(),
        ListTerminalImportsQuery {
            kind: Some(ConversationKindWire::Manager),
            ..ListTerminalImportsQuery::default()
        },
        env.clone(),
    )
    .await?;
    assert_eq!(
        pm_list.sessions[0].imported_conversation_id,
        Some(imported.conversation_id)
    );
    assert!(!pm_list.sessions[0].resumed_in_other_kind);

    let coding_list = list_terminal_imports_with_env(
        &fixture.context,
        alpha_id.clone(),
        ListTerminalImportsQuery {
            kind: Some(ConversationKindWire::Coding),
            ..ListTerminalImportsQuery::default()
        },
        env.clone(),
    )
    .await?;
    assert_eq!(coding_list.sessions[0].imported_conversation_id, None);
    assert!(coding_list.sessions[0].resumed_in_other_kind);

    let coding_preview = preview_terminal_import_with_env(
        &fixture.context,
        alpha_id.clone(),
        "cc",
        "cc-alpha",
        PreviewTerminalImportQuery {
            kind: Some(ConversationKindWire::Coding),
            ..PreviewTerminalImportQuery::default()
        },
        env.clone(),
    )
    .await?;
    assert_eq!(coding_preview.session.imported_conversation_id, None);
    assert!(coding_preview.session.resumed_in_other_kind);

    let cross_kind_resume = import_terminal_session_with_env(
        &fixture.context,
        alpha_id.clone(),
        make_import_request(
            &cc,
            TerminalSessionImportModeWire::Resume,
            Some(ConversationKindWire::Coding),
            None,
        ),
        env.clone(),
    )
    .await;
    assert!(cross_kind_resume.is_err_and(|err| {
        err.status_code() == StatusCode::CONFLICT
            && err.error_code() == "session_already_resumed_in_other_kind"
    }));

    let (fork_status, Json(coding_fork)) = import_terminal_session_with_env(
        &fixture.context,
        alpha_id,
        make_import_request(
            &cc,
            TerminalSessionImportModeWire::Fork,
            Some(ConversationKindWire::Coding),
            None,
        ),
        env,
    )
    .await?;
    assert_eq!(fork_status, StatusCode::CREATED);
    assert_eq!(coding_fork.kind, Some(ConversationKindWire::Coding));
    assert_ne!(coding_fork.conversation_id, imported.conversation_id);

    fixture.shutdown_context().await;
    Ok(())
}

#[tokio::test]
async fn terminal_import_rejects_unsupported_conversation_kinds() -> Result<(), ApiTestError> {
    let (fixture, alpha_id, env) = setup_two_project_import_fixture("bs-ti-bad-kind").await?;
    let cc = HarnessId::parse("cc")?;
    for bad_kind in [
        ConversationKindWire::Subagent,
        ConversationKindWire::Scratch,
        ConversationKindWire::Unknown,
    ] {
        let rejected = import_terminal_session_with_env(
            &fixture.context,
            alpha_id.clone(),
            make_import_request(
                &cc,
                TerminalSessionImportModeWire::Resume,
                Some(bad_kind),
                None,
            ),
            env.clone(),
        )
        .await;
        assert!(rejected.is_err_and(|err| {
            err.status_code() == StatusCode::BAD_REQUEST
                && err.error_code() == "invalid_conversation_kind"
        }));
    }
    fixture.shutdown_context().await;
    Ok(())
}

#[tokio::test]
async fn terminal_import_auth_matrix_separates_coding_and_manager_permissions()
-> Result<(), ApiTestError> {
    let (fixture, alpha_id, env) = setup_two_project_import_fixture("bs-ti-pm-auth").await?;
    drop(env);
    let store = &fixture.context.store;
    let scope = PermissionScope::Project(alpha_id.clone());

    let pm_write = build_session_with_grants(
        store,
        "pm-write-only",
        &[(Permission::ProjectManagerWrite, scope.clone())],
    )?;
    let vm_use = build_session_with_grants(
        store,
        "vm-use-only",
        &[(Permission::ProjectVmUse, scope.clone())],
    )?;
    let pm_read = build_session_with_grants(
        store,
        "pm-read-only",
        &[(Permission::ProjectManagerRead, scope.clone())],
    )?;
    let vm_read =
        build_session_with_grants(store, "vm-read-only", &[(Permission::ProjectVmRead, scope)])?;

    assert_eq!(
        authorize_import_kind(&pm_write, &alpha_id, Some(ConversationKindWire::Manager)).ok(),
        Some(ConversationKind::Manager)
    );
    assert_eq!(
        authorize_import_kind(&vm_use, &alpha_id, None).ok(),
        Some(ConversationKind::Coding)
    );

    let denied_cases = [
        (&pm_write, None, StatusCode::NOT_FOUND),
        (
            &pm_write,
            Some(ConversationKindWire::Coding),
            StatusCode::NOT_FOUND,
        ),
        (
            &pm_write,
            Some(ConversationKindWire::Scratch),
            StatusCode::BAD_REQUEST,
        ),
        (
            &vm_use,
            Some(ConversationKindWire::Manager),
            StatusCode::NOT_FOUND,
        ),
        (
            &pm_read,
            Some(ConversationKindWire::Manager),
            StatusCode::NOT_FOUND,
        ),
        (&vm_read, None, StatusCode::NOT_FOUND),
        (
            &vm_read,
            Some(ConversationKindWire::Manager),
            StatusCode::NOT_FOUND,
        ),
        (
            &vm_read,
            Some(ConversationKindWire::Scratch),
            StatusCode::NOT_FOUND,
        ),
    ];
    for (sess, kind, expected_status) in denied_cases {
        assert!(
            authorize_import_kind(sess, &alpha_id, kind)
                .is_err_and(|err| err.status_code() == expected_status)
        );
    }

    let unknown_project = ProjectId::new("proj-unknown");
    assert!(
        authorize_import_kind(
            &pm_read,
            &unknown_project,
            Some(ConversationKindWire::Manager)
        )
        .is_err_and(|err| err.status_code() == StatusCode::NOT_FOUND)
    );

    fixture.shutdown_context().await;
    Ok(())
}

#[tokio::test]
async fn terminal_import_handlers_enforce_manager_and_coding_rbac() -> Result<(), ApiTestError> {
    let (fixture, alpha_id, env) = setup_two_project_import_fixture("bs-ti-pm-handlers").await?;
    drop(env);
    let cc = HarnessId::parse("cc")?;
    let store = &fixture.context.store;

    let pm_write_only = build_session_with_grants(
        store,
        "pm-write-handler",
        &[(
            Permission::ProjectManagerWrite,
            PermissionScope::Project(alpha_id.clone()),
        )],
    )?;
    let vm_use_only = build_session_with_grants(
        store,
        "vm-use-handler",
        &[(
            Permission::ProjectVmUse,
            PermissionScope::Project(alpha_id.clone()),
        )],
    )?;

    let pm_list_ok = list_terminal_imports(
        pm_write_only.clone(),
        State(Arc::clone(&fixture.context)),
        AxumPath(alpha_id.as_str().to_owned()),
        Query(ListTerminalImportsQuery {
            kind: Some(ConversationKindWire::Manager),
            ..ListTerminalImportsQuery::default()
        }),
    )
    .await;
    assert!(pm_list_ok.is_ok());

    let pm_list_coding_denied = list_terminal_imports(
        pm_write_only.clone(),
        State(Arc::clone(&fixture.context)),
        AxumPath(alpha_id.as_str().to_owned()),
        Query(ListTerminalImportsQuery::default()),
    )
    .await;
    assert!(pm_list_coding_denied.is_err_and(|err| err.status_code() == StatusCode::NOT_FOUND));

    let vm_preview_pm_denied = preview_terminal_import(
        vm_use_only.clone(),
        State(Arc::clone(&fixture.context)),
        AxumPath((
            alpha_id.as_str().to_owned(),
            String::from("cc"),
            String::from("cc-alpha"),
        )),
        Query(PreviewTerminalImportQuery {
            kind: Some(ConversationKindWire::Manager),
            ..PreviewTerminalImportQuery::default()
        }),
    )
    .await;
    assert!(vm_preview_pm_denied.is_err_and(|err| err.status_code() == StatusCode::NOT_FOUND));

    let pm_import_coding_denied = import_terminal_session(
        pm_write_only,
        State(Arc::clone(&fixture.context)),
        AxumPath(alpha_id.as_str().to_owned()),
        Json(make_import_request(
            &cc,
            TerminalSessionImportModeWire::Resume,
            Some(ConversationKindWire::Coding),
            None,
        )),
    )
    .await;
    assert!(pm_import_coding_denied.is_err_and(|err| err.status_code() == StatusCode::NOT_FOUND));

    let vm_import_pm_denied = import_terminal_session(
        vm_use_only,
        State(Arc::clone(&fixture.context)),
        AxumPath(alpha_id.as_str().to_owned()),
        Json(make_import_request(
            &cc,
            TerminalSessionImportModeWire::Resume,
            Some(ConversationKindWire::Manager),
            None,
        )),
    )
    .await;
    assert!(vm_import_pm_denied.is_err_and(|err| err.status_code() == StatusCode::NOT_FOUND));

    fixture.shutdown_context().await;
    Ok(())
}
