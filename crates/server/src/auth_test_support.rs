// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::access::{AccessStore, CreateAccessLinkSpec, RoleId, SEEDED_OWNER_ROLE_NAME};
use beamshift_store::{SqliteStore, StoreError};

use crate::auth::AuthenticatedSession;

pub fn session_for_role(
    store: &SqliteStore,
    role_id: RoleId,
) -> Result<AuthenticatedSession, StoreError> {
    let (_, secret) = store.create_access_link(&CreateAccessLinkSpec {
        role_id,
        label: Some(String::from("test-session")),
        single_use: true,
        ttl_secs: Some(600),
        created_by_link_id: None,
    })?;
    let Some((_, resolved)) = store.redeem_access_link(&secret, 3600)? else {
        return Err(StoreError::UnexpectedRowCount {
            operation: "redeem test access link",
            expected: 1,
            actual: 0,
        });
    };
    let Some(permissions) = store.effective_role_permissions(resolved.role_id)? else {
        return Err(StoreError::UnexpectedRowCount {
            operation: "load test role permissions",
            expected: 1,
            actual: 0,
        });
    };
    Ok(AuthenticatedSession {
        session: resolved,
        permissions,
    })
}

pub fn owner_session(store: &SqliteStore) -> Result<AuthenticatedSession, StoreError> {
    let Some(owner) = store.get_role_by_name(SEEDED_OWNER_ROLE_NAME)? else {
        return Err(StoreError::UnexpectedRowCount {
            operation: "lookup seeded owner role",
            expected: 1,
            actual: 0,
        });
    };
    session_for_role(store, owner.id)
}
