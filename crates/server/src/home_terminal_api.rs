// SPDX-License-Identifier: AGPL-3.0-only

use std::env;
use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use beamshift_confined_fs::ConfinedRoot;
use beamshift_contracts::{OpenHomeTerminalRequest, OpenTabResponse};
use beamshift_core::access::Permission;
use beamshift_core::host_shell::host_shell_name;
use beamshift_core::project::ProjectStore;
use beamshift_core::terminal::LaunchSpec;
use tokio::task;

use crate::api::{ApiError, clamp_terminal_size};
use crate::auth::AuthenticatedSession;
use crate::fs_browse::path_has_control_chars;
use crate::routes::ServerContext;
use crate::tab_launch::{complete_detached, open_reserved_project_tab};

pub async fn open_home_terminal_tab(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Json(payload): Json<OpenHomeTerminalRequest>,
) -> Result<(StatusCode, Json<OpenTabResponse>), ApiError> {
    session.require_untargeted(Permission::HostShellUse)?;
    let size = clamp_terminal_size(payload.cols, payload.rows)?;

    let opened = complete_detached(async move {
        let store = Arc::clone(&context.store);
        let project = task::spawn_blocking(move || {
            let home_dir = resolve_verified_home_dir()?;
            store
                .ensure_implicit_home_project(&home_dir)
                .map_err(ApiError::from_store)
        })
        .await
        .map_err(|_| ApiError::internal("home terminal storage task failed"))??;

        let spec = LaunchSpec::LocalShell {
            project_id: project.id,
            project_path: project.root_path,
            label: host_shell_name(),
        };
        open_reserved_project_tab(&context, spec, size, None).await
    })
    .await?;

    Ok((
        StatusCode::CREATED,
        Json(OpenTabResponse {
            id: opened.id.into_inner(),
        }),
    ))
}

fn resolve_verified_home_dir() -> Result<String, ApiError> {
    resolve_verified_home_dir_from(env::var_os("HOME"))
}

fn resolve_verified_home_dir_from(raw: Option<OsString>) -> Result<String, ApiError> {
    let Some(value) = raw.filter(|item| !item.is_empty()) else {
        return Err(ApiError::unavailable(
            "home_dir_unavailable",
            "Host home directory is not configured.",
        ));
    };
    let candidate = Path::new(&value);
    if path_has_control_chars(candidate) || !candidate.is_absolute() {
        return Err(ApiError::unavailable(
            "home_dir_unavailable",
            "Host home directory path is invalid.",
        ));
    }
    let root = ConfinedRoot::open(candidate).map_err(|_| {
        ApiError::unavailable(
            "home_dir_unavailable",
            "Host home directory does not exist or is not accessible.",
        )
    })?;
    if path_has_control_chars(root.as_path()) {
        return Err(ApiError::unavailable(
            "home_dir_unavailable",
            "Host home directory path is invalid.",
        ));
    }
    root.into_path_buf()
        .into_os_string()
        .into_string()
        .map_err(|_| {
            ApiError::unavailable(
                "home_dir_unavailable",
                "Host home directory path is not valid UTF-8.",
            )
        })
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;

    use axum::extract::{Path as AxumPath, Query, State};
    use axum::http::StatusCode;
    use beamshift_contracts::{
        OpenHomeTerminalRequest, OpenTabRequest, TabOwnerWire, UpdateProjectRequest,
    };
    use beamshift_core::access::{
        AccessStore, AppendPermissionEventSpec, LedgerEventType, Permission, PermissionScope,
    };
    use beamshift_core::change::{ChangeScope, ChangeSignal, ChangeTopic};
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use beamshift_core::terminal::{TabId, TabKind, TabMeta, TabOwner, TabState};
    use uuid::Uuid;

    use super::resolve_verified_home_dir_from;
    use crate::api::tests::StopVmRouteFixture;
    use crate::api::{
        DeleteProjectQuery, delete_project, list_projects, open_tab, tab_to_summary, update_project,
    };
    use crate::auth_test_support::{owner_session, session_for_role};
    use crate::session_sockets::SocketPermissionCheck;
    use crate::ws::{SocketSubject, signal_allowed_for_permissions};

    struct CleanupDir(PathBuf);

    impl Drop for CleanupDir {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.0)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!("failed to clean test dir {}: {err}", self.0.display());
            }
        }
    }

    #[test]
    fn resolve_verified_home_dir_fails_closed_for_missing_relative_and_file_paths()
    -> Result<(), Box<dyn std::error::Error>> {
        let unset = resolve_verified_home_dir_from(None)
            .err()
            .ok_or("expected error")?;
        assert_eq!(unset.status_code(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(unset.error_code(), "home_dir_unavailable");

        let empty = resolve_verified_home_dir_from(Some(OsString::new()))
            .err()
            .ok_or("expected error")?;
        assert_eq!(empty.status_code(), StatusCode::SERVICE_UNAVAILABLE);

        let relative = resolve_verified_home_dir_from(Some(OsString::from("relative/home")))
            .err()
            .ok_or("expected error")?;
        assert_eq!(relative.status_code(), StatusCode::SERVICE_UNAVAILABLE);

        let control = resolve_verified_home_dir_from(Some(OsString::from("/tmp/bad\npath")))
            .err()
            .ok_or("expected error")?;
        assert_eq!(control.status_code(), StatusCode::SERVICE_UNAVAILABLE);

        let dir = std::env::temp_dir().join(format!("bs-home-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        let _guard = CleanupDir(dir.clone());

        let file_path = dir.join("not-a-dir");
        fs::write(&file_path, "x")?;
        let file_err = resolve_verified_home_dir_from(Some(file_path.into_os_string()))
            .err()
            .ok_or("expected error")?;
        assert_eq!(file_err.status_code(), StatusCode::SERVICE_UNAVAILABLE);

        let missing_err =
            resolve_verified_home_dir_from(Some(dir.join("missing").into_os_string()))
                .err()
                .ok_or("expected error")?;
        assert_eq!(missing_err.status_code(), StatusCode::SERVICE_UNAVAILABLE);

        let resolved = resolve_verified_home_dir_from(Some(dir.clone().into_os_string()))
            .map_err(|err| format!("unexpected error: {}", err.message()))?;
        assert_eq!(PathBuf::from(resolved), fs::canonicalize(&dir)?);
        Ok(())
    }

    #[tokio::test]
    async fn home_terminal_explicit_project_endpoints_hide_implicit_row()
    -> Result<(), Box<dyn std::error::Error>> {
        let (fixture, defer_signal) = StopVmRouteFixture::new("beamshift-home-term-hide").await?;
        drop(defer_signal);

        let proj_dir = fixture.dir.path.join("explicit-proj");
        fs::create_dir_all(&proj_dir)?;
        let explicit = fixture.context.store.create_project(&NewProject {
            id: ProjectId::new("proj-explicit-1"),
            name: String::from("Explicit"),
            root_path: proj_dir.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        let home_dir = fixture.dir.path.join("fake-home");
        fs::create_dir_all(&home_dir)?;
        let implicit = fixture
            .context
            .store
            .ensure_implicit_home_project(&home_dir.to_string_lossy())?;

        let owner = owner_session(&fixture.context.store)?;
        let listed = list_projects(owner.clone(), State(Arc::clone(&fixture.context)))
            .await
            .map_err(|err| err.message().to_owned())?
            .0;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, explicit.id.as_str());

        let patch_err = update_project(
            owner.clone(),
            State(Arc::clone(&fixture.context)),
            AxumPath(implicit.id.as_str().to_owned()),
            axum::Json(UpdateProjectRequest {
                name: String::from("Hijack"),
                root_path: None,
            }),
        )
        .await
        .err()
        .ok_or("expected implicit project update to fail")?;
        assert_eq!(patch_err.status_code(), StatusCode::NOT_FOUND);
        assert_eq!(patch_err.error_code(), "project_not_found");

        let delete_err = delete_project(
            owner.clone(),
            State(Arc::clone(&fixture.context)),
            AxumPath(implicit.id.as_str().to_owned()),
            Query(DeleteProjectQuery {
                force: Some(1),
                delete_files: None,
            }),
        )
        .await
        .err()
        .ok_or("expected implicit project delete to fail")?;
        assert_eq!(delete_err.status_code(), StatusCode::NOT_FOUND);
        assert_eq!(delete_err.error_code(), "project_not_found");

        let project_tab_err = open_tab(
            owner,
            State(Arc::clone(&fixture.context)),
            AxumPath(implicit.id.as_str().to_owned()),
            axum::Json(OpenTabRequest::Local {
                worktree_id: None,
                branch: None,
                create_worktree: false,
                cols: 80,
                rows: 24,
            }),
        )
        .await
        .err()
        .ok_or("expected /api/projects/{implicit}/tabs to fail")?;
        assert_eq!(project_tab_err.status_code(), StatusCode::NOT_FOUND);
        assert_eq!(project_tab_err.error_code(), "project_not_found");

        fixture.shutdown_context().await;
        Ok(())
    }

    #[tokio::test]
    async fn home_terminal_rbac_restricts_launch_tabs_sockets_and_signals()
    -> Result<(), Box<dyn std::error::Error>> {
        let (fixture, defer_signal) = StopVmRouteFixture::new("beamshift-home-term-rbac").await?;
        drop(defer_signal);

        let proj_dir = fixture.dir.path.join("explicit-proj");
        fs::create_dir_all(&proj_dir)?;
        let explicit = fixture.context.store.create_project(&NewProject {
            id: ProjectId::new("proj-explicit-2"),
            name: String::from("Explicit"),
            root_path: proj_dir.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        let home_dir = fixture.dir.path.join("fake-home");
        fs::create_dir_all(&home_dir)?;

        let owner = owner_session(&fixture.context.store)?;
        let collab_role = fixture.context.store.create_role("project-shell-collab")?;
        for (scope, permission) in [
            (
                PermissionScope::Project(explicit.id),
                Permission::ProjectShellLocal,
            ),
            (PermissionScope::Global, Permission::HostScratchUse),
        ] {
            drop(
                fixture
                    .context
                    .store
                    .append_permission_event(&AppendPermissionEventSpec {
                        role_id: collab_role.id,
                        scope,
                        permission,
                        event_type: LedgerEventType::Granted,
                        actor_link_id: None,
                    })?,
            );
        }
        let collab = session_for_role(&fixture.context.store, collab_role.id)?;

        let forbidden = super::open_home_terminal_tab(
            collab.clone(),
            State(Arc::clone(&fixture.context)),
            axum::Json(OpenHomeTerminalRequest { cols: 80, rows: 24 }),
        )
        .await
        .err()
        .ok_or("expected collaborator without HostShellUse to be denied")?;
        assert_eq!(forbidden.status_code(), StatusCode::FORBIDDEN);

        let home_tab = TabMeta {
            id: TabId::new("tab-home-1"),
            owner: TabOwner::Project(ProjectId::implicit_home()),
            kind: TabKind::Local,
            label: String::from("bash"),
            entrypoint: None,
            vm_id: None,
            workdir: Some(home_dir.to_string_lossy().into_owned()),
            title: None,
            state: TabState::Running,
            created_at: 1,
        };
        assert!(owner.can_read_tab(&home_tab));
        assert!(owner.require_tab_access(&home_tab).is_ok());
        assert!(!collab.can_read_tab(&home_tab));
        assert!(collab.require_tab_access(&home_tab).is_err());

        let socket_check = SocketPermissionCheck::Tab {
            owner: home_tab.owner.clone(),
            is_local_shell: true,
        };
        assert!(socket_check.is_allowed(&owner.permissions));
        assert!(!socket_check.is_allowed(&collab.permissions));

        let home_signal = ChangeSignal::scoped(ChangeTopic::Tabs, ChangeScope::HomeTerminal);
        let to_subject = |session: &crate::auth::AuthenticatedSession| SocketSubject {
            auth_session: session.session.session_id,
            role_id: session.session.role_id,
            link_id: session.session.link_id,
        };
        assert!(signal_allowed_for_permissions(
            &home_signal,
            &owner.permissions,
            to_subject(&owner),
        ));
        assert!(!signal_allowed_for_permissions(
            &home_signal,
            &collab.permissions,
            to_subject(&collab),
        ));
        assert_eq!(tab_to_summary(home_tab).owner, TabOwnerWire::HomeTerminal);

        fixture.shutdown_context().await;
        Ok(())
    }
}
