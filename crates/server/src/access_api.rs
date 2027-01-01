// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::extract::{Path, Request, State};
use axum::http::header::CACHE_CONTROL;
use axum::http::{HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{get, patch, post};
use beamshift_contracts::{
    AccessLinkDto, AccessLinkStatusWire, AccessNamespaceDto, AccessPermissionDto, AccessSchemaDto,
    CreateAccessLinkRequest, CreateAccessLinkResponse, CreateRoleRequest, EffectivePermissionsDto,
    ExplicitGrantsDto, LedgerEventTypeWire, MeResponse, MutateRolePermissionRequest,
    PermissionImplicationDto, PermissionLedgerEntryDto, PermissionTargetKindWire,
    RevokeAccessLinkResponse, RoleDetailResponse, RoleSummaryDto, UpdateAccessLinkRequest,
    UpdateRoleRequest,
};
use beamshift_core::access::{
    AccessLinkId, AccessLinkRecord, AccessLinkStatus, AccessStore, AppendPermissionEventSpec,
    CreateAccessLinkSpec, EffectiveRolePermissions, LedgerEventType, Permission, PermissionId,
    PermissionLedgerEntry, PermissionRegistry, PermissionScope, PermissionTargetKind, RoleId,
    RoleRecord,
};
use beamshift_core::namespace::NamespaceId;
use beamshift_core::project::ProjectId;
use beamshift_store::{AccessStoreError, SqliteStore, StoreError};
use tokio::task::{self, JoinError};
use tracing::{debug, error};

use crate::api::ApiError;
use crate::auth::AuthenticatedSession;
use crate::http_ranges::set_header;
use crate::routes::ServerContext;

const DEFAULT_SINGLE_USE_TTL_MINS: u32 = 10;
const MAX_SINGLE_USE_TTL_MINS: u32 = 1_440;
const MAX_REUSABLE_TTL_MINS: u32 = 525_600;

pub fn routes() -> Router<Arc<ServerContext>> {
    Router::new()
        .route("/api/me", get(get_me))
        .route("/api/access/roles", get(list_roles).post(create_role))
        .route(
            "/api/access/roles/{id}",
            get(get_role).patch(update_role).delete(delete_role),
        )
        .route(
            "/api/access/roles/{id}/permissions",
            post(mutate_role_permission),
        )
        .route(
            "/api/access/links",
            get(list_access_links).post(create_access_link),
        )
        .route("/api/access/links/{id}", patch(update_access_link))
        .route("/api/access/links/{id}/revoke", post(revoke_access_link))
        .layer(middleware::from_fn(attach_no_store_header))
}

async fn attach_no_store_header(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    set_header(
        response.headers_mut(),
        CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    response
}

pub async fn get_me(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
) -> Json<MeResponse> {
    Json(MeResponse {
        link_id: session.session.link_id.as_i64(),
        label: session.session.link_label,
        role_id: session.session.role_id.as_i64(),
        role_name: session.session.role_name,
        effective: effective_permissions_to_dto(&session.permissions),
        schema: access_schema_to_dto(context.store.permission_registry()),
    })
}

pub async fn list_roles(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
) -> Result<Json<Vec<RoleSummaryDto>>, ApiError> {
    session.require_untargeted(Permission::AccessRolesRead)?;
    let store = Arc::clone(&context.store);
    let summaries = task::spawn_blocking(move || load_role_summaries(&store))
        .await
        .map_err(|err| storage_task_failed(&err))??;
    Ok(Json(summaries))
}

pub async fn get_role(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
) -> Result<Json<RoleDetailResponse>, ApiError> {
    session.require_untargeted(Permission::AccessRolesRead)?;
    let role_id = parse_role_id(id)?;
    let store = Arc::clone(&context.store);
    let detail = task::spawn_blocking(move || load_role_detail(&store, role_id))
        .await
        .map_err(|err| storage_task_failed(&err))??;
    Ok(Json(detail))
}

pub async fn create_role(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Json(payload): Json<CreateRoleRequest>,
) -> Result<(StatusCode, Json<RoleSummaryDto>), ApiError> {
    session.require_untargeted(Permission::AccessRolesWrite)?;
    let store = Arc::clone(&context.store);
    let created = task::spawn_blocking(move || store.create_role(&payload.name))
        .await
        .map_err(|err| storage_task_failed(&err))?
        .map_err(|err| map_store_error(&err))?;

    let empty = EffectiveRolePermissions::default();
    Ok((
        StatusCode::CREATED,
        Json(role_summary_to_dto(created, &empty, 0)),
    ))
}

pub async fn update_role(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
    Json(payload): Json<UpdateRoleRequest>,
) -> Result<Json<RoleSummaryDto>, ApiError> {
    session.require_untargeted(Permission::AccessRolesWrite)?;
    let role_id = parse_role_id(id)?;
    let caller_permissions = Arc::clone(&session.permissions);
    let store = Arc::clone(&context.store);
    let summary = task::spawn_blocking(move || {
        require_role_superset(
            &store,
            &caller_permissions,
            role_id,
            false,
            "Cannot modify a role with permissions you do not hold.",
        )?;
        let updated = store
            .rename_role(role_id, &payload.name)
            .map_err(|err| map_store_error(&err))?;
        let effective = store
            .effective_role_permissions(role_id)
            .map_err(|err| map_store_error(&err))?
            .ok_or_else(|| role_not_found_error(role_id))?;
        let active_link_count = store
            .active_link_count_for_role(role_id)
            .map_err(|err| map_store_error(&err))?;
        Ok::<_, ApiError>(role_summary_to_dto(updated, &effective, active_link_count))
    })
    .await
    .map_err(|err| storage_task_failed(&err))??;

    Ok(Json(summary))
}

pub async fn delete_role(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
) -> Result<StatusCode, ApiError> {
    session.require_untargeted(Permission::AccessRolesWrite)?;
    let role_id = parse_role_id(id)?;
    let caller_permissions = Arc::clone(&session.permissions);
    let store = Arc::clone(&context.store);
    task::spawn_blocking(move || {
        require_role_superset(
            &store,
            &caller_permissions,
            role_id,
            false,
            "Cannot delete a role with permissions you do not hold.",
        )?;
        store
            .delete_role(role_id)
            .map_err(|err| map_store_error(&err))
    })
    .await
    .map_err(|err| storage_task_failed(&err))??;

    Ok(StatusCode::NO_CONTENT)
}

pub async fn mutate_role_permission(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
    Json(payload): Json<MutateRolePermissionRequest>,
) -> Result<Json<RoleSummaryDto>, ApiError> {
    session.require_untargeted(Permission::AccessRolesWrite)?;
    let role_id = parse_role_id(id)?;
    let permission = parse_permission_id(payload.permission_id)?;
    let event_type = parse_event_type(payload.event_type)?;
    let scope = parse_permission_scope(payload.project_id)?;
    scope
        .validate_for(permission)
        .map_err(|err| ApiError::bad_request("invalid_permission_scope", err.to_string()))?;

    if let PermissionScope::Project(ref project_id) = scope {
        session.require_project(Permission::ProjectRead, project_id)?;
    }
    if event_type == LedgerEventType::Granted
        && !session.permissions.allows_scope(permission, &scope)
    {
        return Err(ApiError::forbidden(
            "forbidden",
            "Cannot grant a permission you do not hold.",
        ));
    }

    let caller_role_id = session.session.role_id;
    let caller_permissions = Arc::clone(&session.permissions);
    let spec = AppendPermissionEventSpec {
        role_id,
        scope,
        permission,
        event_type,
        actor_link_id: Some(session.session.link_id),
    };
    let store = Arc::clone(&context.store);
    let (summary, effective) = task::spawn_blocking(move || {
        require_role_superset(
            &store,
            &caller_permissions,
            role_id,
            false,
            "Cannot modify permissions on a role with permissions you do not hold.",
        )?;
        if event_type == LedgerEventType::Revoked
            && role_id == caller_role_id
            && permission == Permission::AccessRolesWrite
            && let Some(role) = store
                .get_role(role_id)
                .map_err(|err| map_store_error(&err))?
            && !role.immutable
        {
            return Err(ApiError::conflict(
                "cannot_revoke_own_role_write",
                "Cannot revoke access.roles.write from your own role.",
            ));
        }
        let entry = store
            .append_permission_event(&spec)
            .map_err(|err| map_store_error(&err))?;
        debug!(
            ledger_entry_id = entry.id,
            role_id = role_id.as_i64(),
            permission_id = permission.id().as_i64(),
            event_type = event_type.as_str(),
            "appended role permission ledger event"
        );
        load_role_summary(&store, role_id)
    })
    .await
    .map_err(|err| storage_task_failed(&err))??;

    let cancelled = context
        .session_sockets
        .recheck_role(role_id, Some(effective.as_ref()));
    if cancelled > 0 {
        debug!(
            role_id = role_id.as_i64(),
            cancelled_sockets = cancelled,
            "disconnected active sockets after role permission update"
        );
    }

    Ok(Json(summary))
}

pub async fn list_access_links(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
) -> Result<Json<Vec<AccessLinkDto>>, ApiError> {
    session.require_untargeted(Permission::AccessLinksRead)?;
    let store = Arc::clone(&context.store);
    let links = task::spawn_blocking(move || store.list_access_links())
        .await
        .map_err(|err| storage_task_failed(&err))?
        .map_err(|err| map_store_error(&err))?;
    Ok(Json(
        links
            .into_iter()
            .map(access_link_to_dto)
            .collect::<Vec<_>>(),
    ))
}

pub async fn create_access_link(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Json(payload): Json<CreateAccessLinkRequest>,
) -> Result<(StatusCode, Json<CreateAccessLinkResponse>), ApiError> {
    session.require_untargeted(Permission::AccessLinksWrite)?;
    let role_id = parse_role_id(payload.role_id)?;
    let ttl_secs = validate_access_link_ttl(payload.single_use, payload.ttl_mins)?;
    let caller_permissions = Arc::clone(&session.permissions);
    let spec = CreateAccessLinkSpec {
        role_id,
        label: payload.label,
        single_use: payload.single_use,
        ttl_secs,
        created_by_link_id: Some(session.session.link_id),
    };
    let store = Arc::clone(&context.store);
    let (link, secret) = task::spawn_blocking(move || {
        require_role_superset(
            &store,
            &caller_permissions,
            role_id,
            false,
            "Cannot create an access link for a role with permissions you do not hold.",
        )?;
        store
            .create_access_link(&spec)
            .map_err(|err| map_store_error(&err))
    })
    .await
    .map_err(|err| storage_task_failed(&err))??;

    debug!(
        link_id = link.id.as_i64(),
        role_id = link.role_id.as_i64(),
        single_use = link.single_use,
        "created access link"
    );

    let redeem_path = format!("/auth/redeem?token={}", secret.expose_secret());
    Ok((
        StatusCode::CREATED,
        Json(CreateAccessLinkResponse {
            link: access_link_to_dto(link),
            redeem_path,
        }),
    ))
}

pub async fn update_access_link(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
    Json(payload): Json<UpdateAccessLinkRequest>,
) -> Result<Json<AccessLinkDto>, ApiError> {
    session.require_untargeted(Permission::AccessLinksWrite)?;
    let link_id = parse_access_link_id(id)?;
    let caller_permissions = Arc::clone(&session.permissions);
    let store = Arc::clone(&context.store);
    let updated = task::spawn_blocking(move || {
        let link = store
            .get_access_link(link_id)
            .map_err(|err| map_store_error(&err))?
            .ok_or_else(|| access_link_not_found_error(link_id))?;
        require_role_superset(
            &store,
            &caller_permissions,
            link.role_id,
            true,
            "Cannot modify an access link for a role with permissions you do not hold.",
        )?;
        store
            .update_access_link_label(link_id, payload.label.as_deref())
            .map_err(|err| map_store_error(&err))
    })
    .await
    .map_err(|err| storage_task_failed(&err))??;

    Ok(Json(access_link_to_dto(updated)))
}

pub async fn revoke_access_link(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
) -> Result<Json<RevokeAccessLinkResponse>, ApiError> {
    session.require_untargeted(Permission::AccessLinksWrite)?;
    let link_id = parse_access_link_id(id)?;
    if link_id == session.session.link_id {
        return Err(ApiError::conflict(
            "cannot_revoke_current_link",
            "Cannot revoke the access link for your current session.",
        ));
    }
    let caller_permissions = Arc::clone(&session.permissions);
    let store = Arc::clone(&context.store);
    let result = task::spawn_blocking(move || {
        let link = store
            .get_access_link(link_id)
            .map_err(|err| map_store_error(&err))?
            .ok_or_else(|| access_link_not_found_error(link_id))?;
        require_role_superset(
            &store,
            &caller_permissions,
            link.role_id,
            true,
            "Cannot revoke an access link for a role with permissions you do not hold.",
        )?;
        store
            .revoke_access_link(link_id)
            .map_err(|err| map_store_error(&err))
    })
    .await
    .map_err(|err| storage_task_failed(&err))??;

    let cancelled_sockets = context.session_sockets.cancel_link(link_id);
    let disconnected_sessions = u64::try_from(result.revoked_session_count()).map_err(|err| {
        error!(%err, "revoked session count overflowed u64");
        ApiError::internal("Failed to format revoked session count.")
    })?;
    debug!(
        link_id = link_id.as_i64(),
        disconnected_sessions, cancelled_sockets, "revoked access link"
    );

    Ok(Json(RevokeAccessLinkResponse {
        link: access_link_to_dto(result.link),
        disconnected_sessions,
    }))
}

fn storage_task_failed(err: &JoinError) -> ApiError {
    error!(%err, "access storage task failed");
    ApiError::internal("Storage task failed.")
}

fn load_role_summaries(store: &SqliteStore) -> Result<Vec<RoleSummaryDto>, ApiError> {
    let summaries = store
        .list_role_summaries()
        .map_err(|err| map_store_error(&err))?;
    Ok(summaries
        .into_iter()
        .map(|record| role_summary_to_dto(record.role, &record.effective, record.active_link_count))
        .collect())
}

fn load_role_summary(
    store: &SqliteStore,
    role_id: RoleId,
) -> Result<(RoleSummaryDto, Arc<EffectiveRolePermissions>), ApiError> {
    let role = store
        .get_role(role_id)
        .map_err(|err| map_store_error(&err))?
        .ok_or_else(|| role_not_found_error(role_id))?;
    let effective = store
        .effective_role_permissions(role_id)
        .map_err(|err| map_store_error(&err))?
        .ok_or_else(|| role_not_found_error(role_id))?;
    let active_link_count = store
        .active_link_count_for_role(role_id)
        .map_err(|err| map_store_error(&err))?;
    Ok((
        role_summary_to_dto(role, &effective, active_link_count),
        effective,
    ))
}

fn load_role_detail(store: &SqliteStore, role_id: RoleId) -> Result<RoleDetailResponse, ApiError> {
    let (role, _) = load_role_summary(store, role_id)?;
    let entries = store
        .list_role_ledger_entries(role_id)
        .map_err(|err| map_store_error(&err))?;
    Ok(RoleDetailResponse {
        role,
        ledger: entries
            .into_iter()
            .map(ledger_entry_to_dto)
            .collect::<Vec<_>>(),
    })
}

fn parse_role_id(raw: i64) -> Result<RoleId, ApiError> {
    RoleId::new(raw).map_err(|err| ApiError::bad_request("invalid_role_id", err.to_string()))
}

fn parse_access_link_id(raw: i64) -> Result<AccessLinkId, ApiError> {
    AccessLinkId::new(raw)
        .map_err(|err| ApiError::bad_request("invalid_access_link_id", err.to_string()))
}

fn parse_permission_id(raw: i64) -> Result<Permission, ApiError> {
    let id = PermissionId::new(raw)
        .map_err(|err| ApiError::bad_request("invalid_permission_id", err.to_string()))?;
    Permission::from_id(id).ok_or_else(|| {
        ApiError::bad_request(
            "unknown_permission_id",
            format!("Unknown permission ID {id}."),
        )
    })
}

fn parse_event_type(wire: LedgerEventTypeWire) -> Result<LedgerEventType, ApiError> {
    match wire {
        LedgerEventTypeWire::Granted => Ok(LedgerEventType::Granted),
        LedgerEventTypeWire::Revoked => Ok(LedgerEventType::Revoked),
        LedgerEventTypeWire::Unknown => Err(ApiError::bad_request(
            "invalid_event_type",
            "Event type must be 'granted' or 'revoked'.",
        )),
    }
}

fn parse_permission_scope(project_id: Option<String>) -> Result<PermissionScope, ApiError> {
    match project_id {
        None => Ok(PermissionScope::Global),
        Some(raw) => {
            if raw.is_empty() || raw != raw.trim() {
                return Err(ApiError::bad_request(
                    "invalid_project_id",
                    "Project ID cannot be blank or padded with whitespace.",
                ));
            }
            Ok(PermissionScope::Project(ProjectId::new(raw)))
        }
    }
}

fn validate_access_link_ttl(
    single_use: bool,
    ttl_mins: Option<u32>,
) -> Result<Option<u64>, ApiError> {
    if single_use {
        let mins = ttl_mins.unwrap_or(DEFAULT_SINGLE_USE_TTL_MINS);
        if !(1..=MAX_SINGLE_USE_TTL_MINS).contains(&mins) {
            return Err(ApiError::bad_request(
                "invalid_ttl",
                format!(
                    "Single-use access link TTL must be between 1 and {MAX_SINGLE_USE_TTL_MINS} minutes."
                ),
            ));
        }
        Ok(Some(Duration::from_mins(u64::from(mins)).as_secs()))
    } else {
        match ttl_mins {
            None => Ok(None),
            Some(mins) if (1..=MAX_REUSABLE_TTL_MINS).contains(&mins) => {
                Ok(Some(Duration::from_mins(u64::from(mins)).as_secs()))
            }
            Some(_) => Err(ApiError::bad_request(
                "invalid_ttl",
                format!(
                    "Reusable access link TTL must be between 1 and {MAX_REUSABLE_TTL_MINS} minutes."
                ),
            )),
        }
    }
}

fn require_role_superset(
    store: &SqliteStore,
    caller_permissions: &EffectiveRolePermissions,
    role_id: RoleId,
    include_archived: bool,
    denied_message: &str,
) -> Result<(), ApiError> {
    let target_perms = if include_archived {
        store.effective_role_permissions_including_archived(role_id)
    } else {
        store.effective_role_permissions(role_id)
    }
    .map_err(|err| map_store_error(&err))?
    .ok_or_else(|| role_not_found_error(role_id))?;
    if !caller_permissions.is_superset_of(&target_perms) {
        return Err(ApiError::forbidden("forbidden", denied_message));
    }
    Ok(())
}

fn role_not_found_error(role_id: RoleId) -> ApiError {
    ApiError::not_found("role_not_found", format!("Role {role_id} not found."))
}

fn access_link_not_found_error(link_id: AccessLinkId) -> ApiError {
    ApiError::not_found(
        "access_link_not_found",
        AccessStoreError::AccessLinkNotFound { id: link_id }.to_string(),
    )
}

fn map_store_error(err: &StoreError) -> ApiError {
    match err {
        StoreError::Access(AccessStoreError::InvalidRoleName) => {
            ApiError::bad_request("invalid_role_name", err.to_string())
        }
        StoreError::Access(AccessStoreError::DuplicateRoleName { .. }) => {
            ApiError::conflict("duplicate_role_name", err.to_string())
        }
        StoreError::Access(AccessStoreError::RoleNotFound { .. }) => {
            ApiError::not_found("role_not_found", err.to_string())
        }
        StoreError::Access(AccessStoreError::RoleImmutable { .. }) => {
            ApiError::forbidden("role_immutable", err.to_string())
        }
        StoreError::Access(AccessStoreError::RoleInUse {
            active_link_count,
            active_session_count,
            ..
        }) => ApiError::conflict(
            "role_in_use",
            format!(
                "Cannot delete a role while it still has active access links ({active_link_count}) or active sessions ({active_session_count})."
            ),
        ),
        StoreError::Access(AccessStoreError::AccessLinkNotFound { .. }) => {
            ApiError::not_found("access_link_not_found", err.to_string())
        }
        StoreError::Access(
            AccessStoreError::InvalidTtl { .. } | AccessStoreError::TtlOverflow { .. },
        ) => ApiError::bad_request("invalid_ttl", err.to_string()),
        StoreError::Access(AccessStoreError::InvalidScope(_)) => {
            ApiError::bad_request("invalid_permission_scope", err.to_string())
        }
        StoreError::ProjectNotFound { .. } => {
            ApiError::not_found("project_not_found", "Project not found.")
        }
        other => {
            error!(
                error = %other,
                cause = other.source().map(tracing::field::display),
                "access storage operation failed"
            );
            ApiError::internal("Failed to complete access operation.")
        }
    }
}

fn access_schema_to_dto(registry: &PermissionRegistry) -> AccessSchemaDto {
    let mut namespaces: Vec<AccessNamespaceDto> = registry
        .namespaces()
        .iter()
        .map(|node| AccessNamespaceDto {
            id: node.id.as_i64(),
            parent_id: node.parent_id.map(NamespaceId::as_i64),
            name: node.name.as_str().to_owned(),
        })
        .collect();
    namespaces.sort_by_key(|ns| ns.id);

    let permissions = registry
        .specs()
        .iter()
        .map(|spec| AccessPermissionDto {
            id: spec.id.as_i64(),
            namespace_id: spec.namespace_id.as_i64(),
            name: spec.name.to_owned(),
            target_kind: spec.target_kind.map(target_kind_to_wire),
        })
        .collect();

    let implications = registry
        .implications()
        .iter()
        .map(|&(from, implies)| PermissionImplicationDto {
            permission_id: from.id().as_i64(),
            implies_permission_id: implies.id().as_i64(),
        })
        .collect();

    AccessSchemaDto {
        namespaces,
        permissions,
        implications,
    }
}

fn role_summary_to_dto(
    role: RoleRecord,
    effective: &EffectiveRolePermissions,
    active_link_count: u64,
) -> RoleSummaryDto {
    RoleSummaryDto {
        id: role.id.as_i64(),
        name: role.name,
        immutable: role.immutable,
        explicit_grants: explicit_grants_to_dto(effective),
        effective: effective_permissions_to_dto(effective),
        active_link_count,
        created_at: role.created_at,
        updated_at: role.updated_at,
    }
}

fn explicit_grants_to_dto(effective: &EffectiveRolePermissions) -> ExplicitGrantsDto {
    ExplicitGrantsDto {
        global_permission_ids: sorted_permission_ids(effective.explicit_global_grants()),
        project_permission_ids: project_permission_ids_map(effective.explicit_project_grants()),
    }
}

fn effective_permissions_to_dto(effective: &EffectiveRolePermissions) -> EffectivePermissionsDto {
    EffectivePermissionsDto {
        global_permission_ids: sorted_permission_ids(effective.effective_global_permissions()),
        project_permission_ids: project_permission_ids_map(
            effective.effective_project_permissions_map(),
        ),
    }
}

fn sorted_permission_ids(permissions: &BTreeSet<Permission>) -> Vec<i64> {
    let mut ids: Vec<i64> = permissions.iter().map(|perm| perm.id().as_i64()).collect();
    ids.sort_unstable();
    ids
}

fn project_permission_ids_map(
    map: &BTreeMap<ProjectId, BTreeSet<Permission>>,
) -> BTreeMap<String, Vec<i64>> {
    map.iter()
        .map(|(project_id, perms)| (project_id.as_str().to_owned(), sorted_permission_ids(perms)))
        .collect()
}

fn ledger_entry_to_dto(entry: PermissionLedgerEntry) -> PermissionLedgerEntryDto {
    let project_id = match entry.scope {
        PermissionScope::Global => None,
        PermissionScope::Project(pid) => Some(pid.into_inner()),
    };
    PermissionLedgerEntryDto {
        id: entry.id,
        role_id: entry.role_id.as_i64(),
        project_id,
        permission_id: entry.permission.id().as_i64(),
        event_type: ledger_event_type_to_wire(entry.event_type),
        actor_link_id: entry.actor_link_id.map(AccessLinkId::as_i64),
        actor_link_label: entry.actor_link_label,
        created_at: entry.created_at,
    }
}

fn access_link_to_dto(record: AccessLinkRecord) -> AccessLinkDto {
    AccessLinkDto {
        id: record.id.as_i64(),
        label: record.label,
        role_id: record.role_id.as_i64(),
        role_name: record.role_name,
        single_use: record.single_use,
        status: access_link_status_to_wire(record.status),
        active_session_count: record.active_session_count,
        expires_at: record.expires_at,
        used_at: record.used_at,
        revoked_at: record.revoked_at,
        created_by_link_id: record.created_by_link_id.map(AccessLinkId::as_i64),
        created_at: record.created_at,
    }
}

const fn target_kind_to_wire(kind: PermissionTargetKind) -> PermissionTargetKindWire {
    match kind {
        PermissionTargetKind::Project => PermissionTargetKindWire::Project,
    }
}

const fn ledger_event_type_to_wire(event_type: LedgerEventType) -> LedgerEventTypeWire {
    match event_type {
        LedgerEventType::Granted => LedgerEventTypeWire::Granted,
        LedgerEventType::Revoked => LedgerEventTypeWire::Revoked,
    }
}

const fn access_link_status_to_wire(status: AccessLinkStatus) -> AccessLinkStatusWire {
    match status {
        AccessLinkStatus::Active => AccessLinkStatusWire::Active,
        AccessLinkStatus::Used => AccessLinkStatusWire::Used,
        AccessLinkStatus::Expired => AccessLinkStatusWire::Expired,
        AccessLinkStatus::Revoked => AccessLinkStatusWire::Revoked,
    }
}
