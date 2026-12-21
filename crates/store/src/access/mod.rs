// SPDX-License-Identifier: AGPL-3.0-only

mod bindings;
mod ledger;
mod links;
mod roles;
mod sync;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use beamshift_core::access::{
    AccessLinkId, AccessLinkRecord, AccessStore, AppendPermissionEventSpec, AuthSessionId,
    CreateAccessLinkSpec, EffectiveRolePermissions, McpSubjectBinding, McpSubjectKind,
    PermissionLedgerEntry, ResolvedAuthSession, RevokeAccessLinkResult, RoleId, RoleRecord,
};
use beamshift_core::auth::{AuthSessionGrant, SecretToken};

use crate::access_error::AccessStoreError;
use crate::{SqliteStore, StoreError, unix_millis_now};

pub(crate) use ledger::{fold_role_permissions_in_conn, list_roles_referencing_project_in_tx};
pub(crate) use sync::{seed_access_control_v39_in_tx, sync_access_registry};

pub(super) fn parse_sqlite_bool(field: &'static str, raw: i64) -> Result<bool, StoreError> {
    match raw {
        0 => Ok(false),
        1 => Ok(true),
        other => Err(StoreError::from(AccessStoreError::InvalidStoredFlag {
            field,
            raw: other,
        })),
    }
}

impl AccessStore for SqliteStore {
    type Error = StoreError;

    fn list_roles(&self) -> Result<Vec<RoleRecord>, Self::Error> {
        self.with_connection(|connection| roles::query_all_roles(connection))
    }

    fn get_role(&self, id: RoleId) -> Result<Option<RoleRecord>, Self::Error> {
        self.with_connection(move |connection| roles::query_role_by_id(connection, id))
    }

    fn get_role_by_name(&self, name: &str) -> Result<Option<RoleRecord>, Self::Error> {
        let name = name.to_owned();
        self.with_connection(move |connection| roles::query_role_by_name(connection, &name))
    }

    fn create_role(&self, name: &str) -> Result<RoleRecord, Self::Error> {
        let now = unix_millis_now()?;
        let name = name.to_owned();
        self.transact_immediate(move |tx| roles::create_role_in_tx(tx, &name, now))
    }

    fn rename_role(&self, id: RoleId, new_name: &str) -> Result<RoleRecord, Self::Error> {
        let now = unix_millis_now()?;
        let new_name = new_name.to_owned();
        self.transact_immediate(move |tx| roles::rename_role_in_tx(tx, id, &new_name, now))
    }

    fn delete_role(&self, id: RoleId) -> Result<(), Self::Error> {
        self.transact_immediate(move |tx| roles::delete_role_in_tx(tx, id))?;
        self.permission_cache.invalidate_role(id);
        Ok(())
    }

    fn append_permission_event(
        &self,
        spec: &AppendPermissionEventSpec,
    ) -> Result<PermissionLedgerEntry, Self::Error> {
        let now = unix_millis_now()?;
        let spec = spec.clone();
        let role_id = spec.role_id;
        let entry = self
            .transact_immediate(move |tx| ledger::append_permission_event_in_tx(tx, &spec, now))?;
        self.permission_cache.invalidate_role(role_id);
        Ok(entry)
    }

    fn list_role_ledger_entries(
        &self,
        role_id: RoleId,
    ) -> Result<Vec<PermissionLedgerEntry>, Self::Error> {
        self.with_connection(move |connection| {
            ledger::list_role_ledger_entries_in_conn(connection, role_id)
        })
    }

    fn fold_role_permissions_uncached(
        &self,
        role_id: RoleId,
    ) -> Result<Option<EffectiveRolePermissions>, Self::Error> {
        let registry = Arc::clone(&self.permission_registry);
        self.transact(move |tx| ledger::fold_role_permissions_in_conn(tx, &registry, role_id))
    }

    fn create_access_link(
        &self,
        spec: &CreateAccessLinkSpec,
    ) -> Result<(AccessLinkRecord, SecretToken), Self::Error> {
        let now = unix_millis_now()?;
        let spec = spec.clone();
        self.transact_immediate(move |tx| links::create_access_link_in_tx(tx, &spec, now))
    }

    fn list_access_links(&self) -> Result<Vec<AccessLinkRecord>, Self::Error> {
        let now = unix_millis_now()?;
        self.with_connection(move |connection| links::list_access_links_in_conn(connection, now))
    }

    fn get_access_link(&self, id: AccessLinkId) -> Result<Option<AccessLinkRecord>, Self::Error> {
        let now = unix_millis_now()?;
        self.with_connection(move |connection| links::get_access_link_in_conn(connection, id, now))
    }

    fn update_access_link_label(
        &self,
        id: AccessLinkId,
        label: Option<&str>,
    ) -> Result<AccessLinkRecord, Self::Error> {
        let now = unix_millis_now()?;
        let label = label.map(str::to_owned);
        self.transact_immediate(move |tx| {
            links::update_access_link_label_in_tx(tx, id, label.as_deref(), now)
        })
    }

    fn revoke_access_link(&self, id: AccessLinkId) -> Result<RevokeAccessLinkResult, Self::Error> {
        let now = unix_millis_now()?;
        self.transact_immediate(move |tx| links::revoke_access_link_in_tx(tx, id, now))
    }

    fn redeem_access_link(
        &self,
        token: &SecretToken,
        session_ttl_secs: u64,
    ) -> Result<Option<(AuthSessionGrant, ResolvedAuthSession)>, Self::Error> {
        let now = unix_millis_now()?;
        let token = token.clone();
        self.transact_immediate(move |tx| {
            links::redeem_access_link_in_tx(tx, &token, session_ttl_secs, now)
        })
    }

    fn resolve_auth_session(
        &self,
        session: &SecretToken,
    ) -> Result<Option<ResolvedAuthSession>, Self::Error> {
        let now = unix_millis_now()?;
        let session = session.clone();
        self.with_connection(move |connection| {
            links::resolve_auth_session_in_conn(connection, &session, now)
        })
    }

    fn is_auth_session_active(&self, session_id: AuthSessionId) -> Result<bool, Self::Error> {
        let now = unix_millis_now()?;
        self.with_connection(move |connection| {
            links::is_auth_session_active_in_conn(connection, session_id, now)
        })
    }

    fn is_access_link_active(&self, link_id: AccessLinkId) -> Result<bool, Self::Error> {
        let now = unix_millis_now()?;
        self.with_connection(move |connection| {
            links::is_access_link_active_in_conn(connection, link_id, now)
        })
    }

    fn set_mcp_subject_binding(
        &self,
        subject_kind: McpSubjectKind,
        subject_id: &str,
        role_id: RoleId,
        link_id: Option<AccessLinkId>,
    ) -> Result<(), Self::Error> {
        let now = unix_millis_now()?;
        let subject_id = subject_id.to_owned();
        self.transact_immediate(move |tx| {
            bindings::set_mcp_subject_binding_in_tx(
                tx,
                subject_kind,
                &subject_id,
                role_id,
                link_id,
                now,
            )
        })
    }

    fn get_mcp_subject_binding(
        &self,
        subject_kind: McpSubjectKind,
        subject_id: &str,
    ) -> Result<Option<McpSubjectBinding>, Self::Error> {
        let subject_id = subject_id.to_owned();
        self.with_connection(move |connection| {
            bindings::get_mcp_subject_binding_in_conn(connection, subject_kind, &subject_id)
        })
    }

    fn delete_mcp_subject_binding(
        &self,
        subject_kind: McpSubjectKind,
        subject_id: &str,
    ) -> Result<(), Self::Error> {
        let subject_id = subject_id.to_owned();
        self.transact_immediate(move |tx| {
            bindings::delete_mcp_subject_binding_in_tx(tx, subject_kind, &subject_id)
        })
    }
}
