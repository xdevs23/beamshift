// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use beamshift_contracts::{
    ConversationKindWire, HarnessId, ManagerTransferModeWire, TerminalSessionImportModeWire,
    TransferManagerConversationRequest,
};
use beamshift_core::access::{Permission, PermissionScope};
use beamshift_core::imported_terminal_session::ImportedTerminalSessionStore;
use beamshift_core::ledger::ConversationId;
use beamshift_core::project::ProjectId;

use super::super::tests::{
    import_terminal_session_with_env, list_terminal_imports_with_env,
    preview_terminal_import_with_env, setup_two_project_import_fixture,
};
use super::super::{ListTerminalImportsQuery, PreviewTerminalImportQuery};
use super::{build_session_with_grants, make_import_request};
use crate::api::tests::ApiTestError;
use crate::manager_api::transfer_conversation;

#[tokio::test]
async fn moving_imported_manager_conversation_detaches_import_binding_across_projects()
-> Result<(), ApiTestError> {
    let (fixture, alpha_id, env) = setup_two_project_import_fixture("bs-ti-pm-transfer").await?;
    let beta_id = ProjectId::new("proj-beta");
    let cc = HarnessId::parse("cc")?;

    let (status, Json(imported)) = import_terminal_session_with_env(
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
    assert_eq!(status, StatusCode::CREATED);
    let moved_conv_id = ConversationId::new(imported.conversation_id);

    let transfer_session = build_session_with_grants(
        &fixture.context.store,
        "pm-transfer",
        &[
            (
                Permission::ProjectManagerWrite,
                PermissionScope::Project(alpha_id.clone()),
            ),
            (
                Permission::ProjectManagerWrite,
                PermissionScope::Project(beta_id.clone()),
            ),
        ],
    )?;

    let (transfer_status, Json(transferred)) = transfer_conversation(
        State(Arc::clone(&fixture.context)),
        transfer_session,
        AxumPath((alpha_id.as_str().to_owned(), moved_conv_id.as_i64())),
        Json(TransferManagerConversationRequest {
            target_project_id: beta_id.as_str().to_owned(),
            mode: ManagerTransferModeWire::Move,
        }),
    )
    .await
    .map_err(|err| {
        ApiTestError::Store(beamshift_store::StoreError::ProjectNotFound {
            id: format!("transfer failed: {err:?}"),
        })
    })?;
    assert_eq!(transfer_status, StatusCode::OK);
    assert_eq!(transferred.conversation.id, moved_conv_id.as_i64());

    assert!(
        fixture
            .context
            .store
            .get_imported_terminal_session(moved_conv_id)?
            .is_none()
    );

    let alpha_list = list_terminal_imports_with_env(
        &fixture.context,
        alpha_id.clone(),
        ListTerminalImportsQuery {
            kind: Some(ConversationKindWire::Manager),
            ..ListTerminalImportsQuery::default()
        },
        env.clone(),
    )
    .await?;
    assert_eq!(alpha_list.sessions.len(), 1);
    assert_eq!(alpha_list.sessions[0].imported_conversation_id, None);
    assert!(!alpha_list.sessions[0].resumed_in_other_kind);

    let alpha_preview = preview_terminal_import_with_env(
        &fixture.context,
        alpha_id.clone(),
        "cc",
        "cc-alpha",
        PreviewTerminalImportQuery {
            kind: Some(ConversationKindWire::Manager),
            ..PreviewTerminalImportQuery::default()
        },
        env.clone(),
    )
    .await?;
    assert_eq!(alpha_preview.session.imported_conversation_id, None);

    let (reimport_status, Json(reimported)) = import_terminal_session_with_env(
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
    assert_eq!(reimport_status, StatusCode::CREATED);
    assert_ne!(reimported.conversation_id, moved_conv_id.as_i64());

    fixture.shutdown_context().await;
    Ok(())
}
