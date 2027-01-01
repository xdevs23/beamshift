// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use beamshift_contracts::{
    HarnessAuthCheckRequest, HarnessAuthCheckResponse, HarnessId, OpenTabResponse,
    StartHarnessLoginRequest,
};
use beamshift_core::access::Permission;
use beamshift_core::terminal::{LaunchSpec, TabOwner, TerminalSize};
use beamshift_harness::HarnessAuthCheckTarget;
use tokio::task;

use crate::api::ApiError;
use crate::auth::AuthenticatedSession;
use crate::harness_auth::{
    build_host_login_command, check_harness_auth, outcome_to_check_response, validate_check_model,
    validate_login_provider,
};
use crate::routes::ServerContext;
use crate::tab_launch::open_terminal_tab;

const DEFAULT_LOGIN_COLS: u16 = 120;
const DEFAULT_LOGIN_ROWS: u16 = 34;

pub async fn check_auth(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(raw_harness): Path<String>,
    payload: Option<Json<HarnessAuthCheckRequest>>,
) -> Result<Json<HarnessAuthCheckResponse>, ApiError> {
    let can_check = session.allows_untargeted(Permission::HostHarnessesManage)
        || session.allows_untargeted(Permission::HostScratchUse)
        || session.allows_any_project(Permission::ProjectVmUse)
        || session.allows_any_project(Permission::ProjectManagerWrite);
    if !can_check {
        return Err(ApiError::forbidden(
            "forbidden",
            "You do not have permission to perform this action.",
        ));
    }
    let harness = parse_registered_harness(&context, &raw_harness)?;
    ensure_harness_consent_allowed(&context, &harness).await?;

    let request = payload.map(|Json(body)| body).unwrap_or_default();
    let provider = validate_login_provider(request.provider.as_deref())?;
    let model = validate_check_model(request.model.as_deref())?;
    let can_run_host_login = session.allows_untargeted(Permission::HostHarnessesManage);
    let toolchain = context.manager_vms.toolchain();
    let outcome = check_harness_auth(
        &context.harnesses,
        toolchain,
        &harness,
        HarnessAuthCheckTarget {
            provider: provider.as_deref(),
            model: model.as_deref(),
        },
        can_run_host_login,
    )
    .await;
    Ok(Json(outcome_to_check_response(
        &context.harnesses,
        toolchain,
        &harness,
        provider.as_deref(),
        can_run_host_login,
        outcome,
    )))
}

pub async fn start_host_login(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(raw_harness): Path<String>,
    Json(payload): Json<StartHarnessLoginRequest>,
) -> Result<(StatusCode, Json<OpenTabResponse>), ApiError> {
    session.require_untargeted(Permission::HostHarnessesManage)?;
    let harness = parse_registered_harness(&context, &raw_harness)?;
    ensure_harness_consent_allowed(&context, &harness).await?;

    let provider = validate_login_provider(payload.provider.as_deref())?;
    let command = build_host_login_command(
        &context.harnesses,
        context.manager_vms.toolchain(),
        &harness,
        provider.as_deref(),
    )?;
    let size = clamp_login_size(payload.cols, payload.rows)?;
    let workdir = std::env::var("HOME")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| String::from("/tmp"));
    let display_name = context.harnesses.display_name(&harness);
    let label = match provider.as_deref() {
        Some(provider_name) => format!("{display_name} login ({provider_name})"),
        None => format!("{display_name} login"),
    };
    let spec = LaunchSpec::HostCommand {
        owner: TabOwner::HostLogin { harness },
        program: command.program,
        args: command.args,
        env: command.env,
        workdir,
        label,
    };
    let opened = open_terminal_tab(context, spec, size, None).await?;
    Ok((
        StatusCode::CREATED,
        Json(OpenTabResponse {
            id: opened.id.into_inner(),
        }),
    ))
}

fn parse_registered_harness(
    context: &ServerContext,
    raw_harness: &str,
) -> Result<HarnessId, ApiError> {
    let harness = HarnessId::parse(raw_harness.trim())
        .map_err(|_| ApiError::bad_request("unknown_harness", "Unknown harness."))?;
    if !context.harnesses.is_registered(&harness) {
        return Err(ApiError::bad_request("unknown_harness", "Unknown harness."));
    }
    Ok(harness)
}

async fn ensure_harness_consent_allowed(
    context: &ServerContext,
    harness: &HarnessId,
) -> Result<(), ApiError> {
    if !context.harnesses.is_nonfree(harness) {
        return Ok(());
    }
    let store = Arc::clone(&context.store);
    let harnesses = Arc::clone(&context.harnesses);
    let target = harness.clone();
    let allowed = task::spawn_blocking(move || harnesses.is_harness_allowed(&store, &target))
        .await
        .map_err(|_| ApiError::internal("storage task failed"))?
        .map_err(ApiError::from_store)?;
    if !allowed {
        return Err(ApiError::forbidden(
            "harness_consent_required",
            format!(
                "{} requires consent before launching",
                context.harnesses.display_name(harness)
            ),
        ));
    }
    Ok(())
}

fn clamp_login_size(cols: u16, rows: u16) -> Result<TerminalSize, ApiError> {
    TerminalSize::new(cols.clamp(2, 500), rows.clamp(2, 200))
        .or_else(|| TerminalSize::new(DEFAULT_LOGIN_COLS, DEFAULT_LOGIN_ROWS))
        .ok_or_else(|| ApiError::bad_request("invalid_size", "Invalid terminal dimensions."))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::error::Error;
    use std::ffi::{OsStr, OsString};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex as StdMutex};

    use axum::Json;
    use axum::body::{Body, to_bytes};
    use axum::extract::{Path as AxumPath, Request, State};
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use beamshift_contracts::{
        ApiErrorDetails, ApiErrorResponse, CheckPathsRequest, HarnessAuthCheckRequest,
        HarnessAuthStateWire, HarnessId, MessageDeliveryMode, OpenTabRequest, ReasoningEffortLevel,
        SendManagerMessageRequest, StartHarnessLoginRequest,
    };
    use beamshift_core::access::{
        AccessStore, AppendPermissionEventSpec, LedgerEventType, Permission, PermissionScope,
    };
    use beamshift_core::ledger::{ConversationId, ConversationKind, LedgerStore, ReasoningEffort};
    use beamshift_core::manager_catalog::{CatalogModel, CatalogWriteGate, ManagerCatalogStore};
    use beamshift_core::manager_session::VmId;
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use beamshift_core::terminal::TabMeta;
    use beamshift_daemon_protocol::client::DaemonClient;
    use beamshift_daemon_protocol::frame::{FrameReader, FrameWriter};
    use beamshift_daemon_protocol::protocol::{
        ClientHello, DaemonCapabilities, LaunchSpecWire, RpcRequest, RpcResponse, TabKindWire,
        TabMetaWire, TabOwnerWire, TabStateWire, VmToolchainWire,
    };
    use beamshift_daemon_protocol::run_dir::RunDirectory;
    use beamshift_harness::{
        BoxFuture, CancelSessionPolicy, CompactSupport, DriverError, ForkSupport,
        HarnessAuthCheckTarget, HarnessAuthSpec, HarnessAuthStatus, HarnessCapabilities,
        HarnessDescriptor, HarnessDiscovery, HarnessDriver, HarnessEntrypoint, HarnessLayer,
        HarnessManifest, HarnessManifestEntry, ImagePromptSupport, SessionStartSpec,
        StartedSession, TurnEventSink,
    };
    use beamshift_isolated_vm::VmToolchain;
    use beamshift_registry::Registry;
    use beamshift_store::SqliteStore;
    use beamshift_voice::VoiceRuntime;
    use tokio::net::UnixListener;
    use tokio::sync::{Mutex, Notify, watch};
    use tokio_util::sync::CancellationToken;
    use tokio_util::task::TaskTracker;
    use uuid::Uuid;

    use super::{check_auth, start_host_login};
    use crate::agentd_bridge::AgentdBroker;
    use crate::api::{close_tab, open_tab};
    use crate::attachments_api::upload_attachment;
    use crate::auth_test_support::{owner_session, session_for_role};
    use crate::board_attachments::BoardAttachmentStore;
    use crate::bus::ChangeHub;
    use crate::clipboard::ClipboardBroker;
    use crate::dashboard::DashboardHub;
    use crate::file_share::FileShareBroker;
    use crate::files_api::check_tab_paths;
    use crate::guest_credentials::GuestCredentials;
    use crate::harness_policy::HarnessPolicy;
    use crate::local_attachments::LocalAttachmentStore;
    use crate::manager_api::send_message;
    use crate::manager_attachments::ManagerAttachmentStore;
    use crate::manager_catalog::{ConversationConfig, config_block};
    use crate::manager_runner::{ManagerRunner, ManagerRunnerConfig};
    use crate::manager_vm::test_support::{
        insert_booting_vm, insert_evicting_vm, insert_tracked_vm,
    };
    use crate::manager_vm::{ManagerVmPool, ManagerVmPoolConfig};
    use crate::mcp_auth::{McpTokenBroker, load_or_create_signing_key};
    use crate::opening_tabs::OpeningTabs;
    use crate::routes::ServerContext;
    use crate::scratch_cleanup::ScratchCleanup;
    use crate::session_git::SessionGitSyncLocks;
    use crate::session_sockets::ActiveSessionSockets;
    use crate::subagent_manager::{SubagentManager, SubagentManagerConfig};
    use crate::title_generator::{AgentdTitleDeriver, TitleGenerator, TitleGeneratorConfig};
    use crate::vm_files::VmFileBroker;

    const AUTH_CC_ENTRYPOINTS: &[HarnessEntrypoint] = &[HarnessEntrypoint {
        id: "cc",
        label: "Claude Code",
        flag: "--entrypoint cc",
        package_name: None,
    }];

    const AUTH_CC_DESC: HarnessDescriptor = HarnessDescriptor {
        id: "cc",
        display_name: "Claude Code",
        short_label: "CC",
        vendor: Some("Anthropic"),
        package_name: "claude-code",
        binary_name: "claude",
        mcp_config_env_var: None,
        mcp_schema_path_prefix: None,
        terminal_entrypoints: AUTH_CC_ENTRYPOINTS,
        accent_css_var: "--brand",
        sort_order: 20,
        capabilities: HarnessCapabilities {
            fork: ForkSupport::Unsupported,
            compact: CompactSupport::Unsupported,
            native_session_resume: false,
            image_prompt_support: ImagePromptSupport::Unsupported,
            loads_guest_vm_prompt_natively: false,
            supports_mid_turn_steer: false,
            cancel_session_policy: CancelSessionPolicy::KeepSession,
        },
    };

    const AUTH_PI_ENTRYPOINTS: &[HarnessEntrypoint] = &[HarnessEntrypoint {
        id: "pi",
        label: "Pi",
        flag: "--entrypoint pi",
        package_name: None,
    }];

    const AUTH_PI_DESC: HarnessDescriptor = HarnessDescriptor {
        id: "pi",
        display_name: "Pi",
        short_label: "PI",
        vendor: None,
        package_name: "pi-coding-agent",
        binary_name: "pi",
        mcp_config_env_var: None,
        mcp_schema_path_prefix: None,
        terminal_entrypoints: AUTH_PI_ENTRYPOINTS,
        accent_css_var: "--live",
        sort_order: 10,
        capabilities: HarnessCapabilities {
            fork: ForkSupport::Unsupported,
            compact: CompactSupport::Unsupported,
            native_session_resume: false,
            image_prompt_support: ImagePromptSupport::Unsupported,
            loads_guest_vm_prompt_natively: false,
            supports_mid_turn_steer: false,
            cancel_session_policy: CancelSessionPolicy::KeepSession,
        },
    };

    type RecordedAuthInvocation = (OsString, Vec<OsString>);

    struct AuthStubDriver {
        descriptor: &'static HarnessDescriptor,
        auth_spec: HarnessAuthSpec,
        status: Arc<StdMutex<HarnessAuthStatus>>,
        checks: Arc<AtomicUsize>,
        invocations: Arc<StdMutex<Vec<RecordedAuthInvocation>>>,
    }

    impl HarnessDriver for AuthStubDriver {
        fn descriptor(&self) -> &'static HarnessDescriptor {
            self.descriptor
        }

        fn auth_spec(&self) -> Option<HarnessAuthSpec> {
            Some(self.auth_spec)
        }

        fn login_args_for(&self, provider: Option<&str>) -> Option<Vec<String>> {
            if self.auth_spec.requires_provider_for_login {
                let trimmed = provider.map(str::trim).filter(|value| !value.is_empty())?;
                return Some(vec![
                    String::from("auth"),
                    String::from("login"),
                    trimmed.to_owned(),
                ]);
            }
            Some(
                self.auth_spec
                    .login_args
                    .iter()
                    .map(|arg| (*arg).to_owned())
                    .collect(),
            )
        }

        fn check_auth_with_command<'a>(
            &'a self,
            program: &'a OsStr,
            prefix_args: &'a [OsString],
            _target: HarnessAuthCheckTarget<'a>,
        ) -> BoxFuture<'a, HarnessAuthStatus> {
            let previous_count = self.checks.fetch_add(1, Ordering::SeqCst);
            assert!(previous_count < usize::MAX);
            if let Ok(mut guard) = self.invocations.lock() {
                guard.push((program.to_os_string(), prefix_args.to_vec()));
            }
            let result = self.status.lock().map_or_else(
                |_| HarnessAuthStatus::Unknown {
                    reason: String::from("lock poisoned"),
                },
                |guard| guard.clone(),
            );
            Box::pin(async move { result })
        }

        fn discover(
            &self,
            _manifest: &HarnessManifest,
        ) -> BoxFuture<'_, Result<HarnessDiscovery, DriverError>> {
            Box::pin(async { Ok(HarnessDiscovery::default()) })
        }

        fn start_session(
            &self,
            _spec: SessionStartSpec,
            _manifest: &HarnessManifest,
            _events: Arc<dyn TurnEventSink>,
        ) -> BoxFuture<'_, Result<StartedSession, DriverError>> {
            Box::pin(async { Err(DriverError::SessionClosed) })
        }
    }

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
            fs::create_dir_all(&path)?;
            Ok(Self { path })
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.path)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!("cleanup failed for {}: {err}", self.path.display());
            }
        }
    }

    struct AuthTestFixture {
        _dir: TempDir,
        project_dir: PathBuf,
        fake_cc_bin: PathBuf,
        context: Arc<ServerContext>,
        auth_checks: Arc<AtomicUsize>,
        pi_checks: Arc<AtomicUsize>,
        cc_invocations: Arc<StdMutex<Vec<RecordedAuthInvocation>>>,
        opened_specs: Arc<StdMutex<Vec<LaunchSpecWire>>>,
        _mem_tx: watch::Sender<Option<crate::dashboard::HostMemorySample>>,
        _wake_rx: tokio::sync::mpsc::UnboundedReceiver<beamshift_core::ledger::ConversationId>,
        daemon_task: tokio::task::JoinHandle<()>,
    }

    struct StubHarnessesBundle {
        policy: Arc<HarnessPolicy>,
        fake_cc_bin: PathBuf,
        cc_checks: Arc<AtomicUsize>,
        pi_checks: Arc<AtomicUsize>,
        cc_invocations: Arc<StdMutex<Vec<RecordedAuthInvocation>>>,
    }

    fn build_stub_harnesses(
        dir: &Path,
        nonfree: bool,
        cc_status: HarnessAuthStatus,
        pi_status: HarnessAuthStatus,
        install_cc_binary: bool,
    ) -> Result<StubHarnessesBundle, Box<dyn Error>> {
        let fake_bin = dir.join("fake-claude");
        if install_cc_binary {
            fs::write(&fake_bin, b"#!/bin/sh\nexit 0\n")?;
            fs::set_permissions(&fake_bin, fs::Permissions::from_mode(0o755))?;
        }
        let cc_checks = Arc::new(AtomicUsize::new(0));
        let pi_checks = Arc::new(AtomicUsize::new(0));
        let cc_invocations = Arc::new(StdMutex::new(Vec::new()));
        let pi_invocations = Arc::new(StdMutex::new(Vec::new()));
        let mut registry = Registry::new();
        registry.push::<dyn HarnessDriver>(Arc::new(AuthStubDriver {
            descriptor: &AUTH_CC_DESC,
            auth_spec: HarnessAuthSpec {
                flake_attr: "harness-cc",
                login_args: &["auth", "login"],
                requires_provider_for_login: false,
                auth_env: &[],
            },
            status: Arc::new(StdMutex::new(cc_status)),
            checks: Arc::clone(&cc_checks),
            invocations: Arc::clone(&cc_invocations),
        }));
        registry.push::<dyn HarnessDriver>(Arc::new(AuthStubDriver {
            descriptor: &AUTH_PI_DESC,
            auth_spec: HarnessAuthSpec {
                flake_attr: "harness-pi",
                login_args: &["auth", "login"],
                requires_provider_for_login: true,
                auth_env: &[],
            },
            status: Arc::new(StdMutex::new(pi_status)),
            checks: Arc::clone(&pi_checks),
            invocations: pi_invocations,
        }));
        let manifest = HarnessManifest::new(
            BTreeMap::new(),
            BTreeMap::from([
                (
                    String::from("claude-code"),
                    HarnessManifestEntry {
                        nonfree,
                        binary: Some(fake_bin.to_string_lossy().into_owned()),
                    },
                ),
                (
                    String::from("pi-coding-agent"),
                    HarnessManifestEntry {
                        nonfree: false,
                        binary: None,
                    },
                ),
            ]),
        )?;
        let layer = Arc::new(HarnessLayer::from_registry(&registry, manifest)?);
        Ok(StubHarnessesBundle {
            policy: Arc::new(HarnessPolicy::new(layer)),
            fake_cc_bin: fake_bin,
            cc_checks,
            pi_checks,
            cc_invocations,
        })
    }

    struct AuthManagerStack {
        manager_vms: Arc<ManagerVmPool>,
        manager_runner: Arc<ManagerRunner>,
        subagents: Arc<SubagentManager>,
        title_generator: Arc<TitleGenerator>,
        schedule_notify: Arc<Notify>,
        board_notify: Arc<Notify>,
        mem_tx: watch::Sender<Option<crate::dashboard::HostMemorySample>>,
        wake_rx: tokio::sync::mpsc::UnboundedReceiver<beamshift_core::ledger::ConversationId>,
    }

    fn build_auth_manager_stack(
        data_dir: &Path,
        store: &Arc<SqliteStore>,
        harnesses: &Arc<HarnessPolicy>,
        bus: &Arc<ChangeHub>,
        agentd: &Arc<AgentdBroker>,
        mcp_auth: &Arc<McpTokenBroker>,
        shutdown: &CancellationToken,
    ) -> AuthManagerStack {
        let (mem_tx, mem_rx) = watch::channel(None);
        let toolchain = VmToolchain {
            agentic_vm_flake: Some(String::from("github:test/beamshift")),
            ..VmToolchain::with_default_nix()
        };
        let manager_vms = Arc::new(ManagerVmPool::new(ManagerVmPoolConfig {
            data_dir: data_dir.to_path_buf(),
            toolchain,
            store: Arc::clone(store),
            harnesses: Arc::clone(harnesses),
            bus: Arc::clone(bus),
            agentd: Arc::clone(agentd),
            mcp_auth: Arc::clone(mcp_auth),
            memory_samples: mem_rx,
            shutdown: shutdown.clone(),
        }));
        let schedule_notify = Arc::new(Notify::new());
        let board_notify = Arc::new(Notify::new());
        let (manager_runner, wake_rx) = ManagerRunner::new(ManagerRunnerConfig {
            store: Arc::clone(store),
            harnesses: Arc::clone(harnesses),
            bus: Arc::clone(bus),
            agentd: Arc::clone(agentd),
            manager_vms: Arc::clone(&manager_vms),
            schedule_notify: Arc::clone(&schedule_notify),
            board_notify: Arc::clone(&board_notify),
            shutdown: shutdown.clone(),
        });
        let subagents = SubagentManager::new(SubagentManagerConfig {
            store: Arc::clone(store),
            harnesses: Arc::clone(harnesses),
            bus: Arc::clone(bus),
            agentd: Arc::clone(agentd),
            mcp_auth: Arc::clone(mcp_auth),
            manager_vms: Arc::clone(&manager_vms),
            manager_runner: Arc::clone(&manager_runner),
            shutdown: shutdown.clone(),
        });
        let title_generator = TitleGenerator::new(TitleGeneratorConfig {
            store: Arc::clone(store),
            harnesses: Arc::clone(harnesses),
            bus: Arc::clone(bus),
            deriver: Arc::new(AgentdTitleDeriver::new(
                Arc::clone(store),
                Arc::clone(agentd),
                Arc::clone(&manager_vms),
                Arc::clone(&manager_runner),
            )),
            shutdown: shutdown.clone(),
        });
        AuthManagerStack {
            manager_vms,
            manager_runner,
            subagents,
            title_generator,
            schedule_notify,
            board_notify,
            mem_tx,
            wake_rx,
        }
    }

    impl AuthTestFixture {
        async fn new(
            prefix: &str,
            nonfree: bool,
            status: HarnessAuthStatus,
        ) -> Result<Self, Box<dyn Error>> {
            Self::with_options(
                prefix,
                nonfree,
                status,
                HarnessAuthStatus::Unauthenticated {
                    detail: String::from("Pi is not signed in."),
                    provider: None,
                    login_args: None,
                },
                true,
            )
            .await
        }

        async fn with_policy(
            prefix: &str,
            policy: Arc<HarnessPolicy>,
        ) -> Result<Self, Box<dyn Error>> {
            let dir = TempDir::new(prefix)?;
            let project_dir = dir.path.join("project");
            fs::create_dir_all(&project_dir)?;
            let bundle = StubHarnessesBundle {
                policy,
                fake_cc_bin: dir.path.join("fake-claude"),
                cc_checks: Arc::new(AtomicUsize::new(0)),
                pi_checks: Arc::new(AtomicUsize::new(0)),
                cc_invocations: Arc::new(StdMutex::new(Vec::new())),
            };
            Self::from_bundle(dir, project_dir, bundle).await
        }

        async fn with_options(
            prefix: &str,
            nonfree: bool,
            cc_status: HarnessAuthStatus,
            pi_status: HarnessAuthStatus,
            install_cc_binary: bool,
        ) -> Result<Self, Box<dyn Error>> {
            let dir = TempDir::new(prefix)?;
            let project_dir = dir.path.join("project");
            fs::create_dir_all(&project_dir)?;
            let bundle =
                build_stub_harnesses(&dir.path, nonfree, cc_status, pi_status, install_cc_binary)?;
            Self::from_bundle(dir, project_dir, bundle).await
        }

        async fn from_bundle(
            dir: TempDir,
            project_dir: PathBuf,
            bundle: StubHarnessesBundle,
        ) -> Result<Self, Box<dyn Error>> {
            let store = Arc::new(SqliteStore::open(&dir.path)?);
            let shutdown = CancellationToken::new();
            let opened_specs = Arc::new(StdMutex::new(Vec::<LaunchSpecWire>::new()));
            let (daemon, daemon_task) =
                connect_recording_daemon(&dir.path, shutdown.clone(), Arc::clone(&opened_specs))
                    .await?;
            let (bus, _defer) = ChangeHub::new();
            let bus = Arc::new(bus);
            let (guest_credentials, clipboard, mcp_auth, agentd) =
                build_test_brokers(&dir.path, &store).await?;
            let stack = build_auth_manager_stack(
                &dir.path,
                &store,
                &bundle.policy,
                &bus,
                &agentd,
                &mcp_auth,
                &shutdown,
            );
            let change_bus = Arc::clone(&bus) as Arc<dyn beamshift_core::change::ChangeBus>;
            let context = Arc::new(ServerContext {
                data_dir: dir.path.clone(),
                store: Arc::clone(&store),
                harnesses: bundle.policy,
                component_rollouts: Arc::new(
                    beamshift_server::component_rollout::ComponentRolloutCoordinator::for_daemon(
                        Arc::clone(&daemon),
                        beamshift_server::build_info::DAEMON_BUILD_HASH,
                    ),
                ),
                daemon,
                vm_attach_lock: Arc::new(Mutex::new(())),
                project_lifecycle_lock: Arc::new(Mutex::new(())),
                git_sync_locks: Arc::new(SessionGitSyncLocks::default()),
                git_prompts: Arc::new(crate::git_prompt::GitPromptBroker::new(
                    dir.path.clone(),
                    Arc::clone(&change_bus),
                )),
                host_command_conclusions: Arc::new(Mutex::new(())),
                host_command_tasks: TaskTracker::new(),
                scratch_cleanup: Arc::new(ScratchCleanup::new(Arc::clone(&store))),
                bus,
                schedule_notify: stack.schedule_notify,
                board_notify: stack.board_notify,
                guest_credentials,
                clipboard,
                mcp_auth,
                agentd,
                manager_vms: stack.manager_vms,
                manager_runner: stack.manager_runner,
                subagents: stack.subagents,
                title_generator: stack.title_generator,
                vm_files: Arc::new(VmFileBroker::new()),
                file_shares: Arc::new(FileShareBroker::new()),
                dashboard: Arc::new(DashboardHub::new()),
                local_attachments: Arc::new(LocalAttachmentStore::open(dir.path.join("uploads"))?),
                manager_attachments: Arc::new(ManagerAttachmentStore::open_under_data_dir(
                    &dir.path,
                )?),
                board_attachments: Arc::new(BoardAttachmentStore::open_under_data_dir(&dir.path)?),
                opening_tabs: Arc::new(OpeningTabs::default()),
                voice: Arc::new(VoiceRuntime::new(&dir.path)),
                session_sockets: Arc::new(ActiveSessionSockets::new()),
                fonts: crate::assets::FontAssetCache::new(None),
                draft_renderer: crate::mcp_tools::test_draft_renderer(&dir.path),
                favicon_cache: Arc::new(crate::favicon_api::FaviconCache::new()?),
                host_tls: Arc::new(crate::tls::TailscaleTlsState::new(change_bus)),
                tls_enabled: false,
                boot_id: String::from("test-boot"),
                handoff_notice: CancellationToken::new(),
                shutdown,
            });
            Ok(Self {
                _dir: dir,
                project_dir,
                fake_cc_bin: bundle.fake_cc_bin,
                context,
                auth_checks: bundle.cc_checks,
                pi_checks: bundle.pi_checks,
                cc_invocations: bundle.cc_invocations,
                opened_specs,
                _mem_tx: stack.mem_tx,
                _wake_rx: stack.wake_rx,
                daemon_task,
            })
        }

        async fn shutdown(self) {
            self.context.shutdown.cancel();
            self.daemon_task.abort();
            drop(self.daemon_task.await);
        }
    }

    type TestBrokers = (
        Arc<GuestCredentials>,
        Arc<ClipboardBroker>,
        Arc<McpTokenBroker>,
        Arc<AgentdBroker>,
    );

    async fn build_test_brokers(
        dir: &Path,
        store: &Arc<SqliteStore>,
    ) -> Result<TestBrokers, Box<dyn Error>> {
        let guest_credentials = Arc::new(GuestCredentials::start(dir.join("guest-creds")).await?);
        let cred_handle = guest_credentials.handle();
        let clipboard = Arc::new(ClipboardBroker::new(
            String::from("http://127.0.0.1:0/clipboard"),
            cred_handle.clone(),
        ));
        let mcp_auth = Arc::new(
            McpTokenBroker::new(
                String::from("http://127.0.0.1:0/mcp"),
                load_or_create_signing_key(dir)?,
                cred_handle.clone(),
            )
            .with_store(Arc::clone(store)),
        );
        let agentd = Arc::new(AgentdBroker::new(
            String::from("ws://127.0.0.1:0/agentd"),
            cred_handle,
        ));
        Ok((guest_credentials, clipboard, mcp_auth, agentd))
    }

    fn handle_recording_daemon_request(
        hello: Option<ClientHello>,
        opened_specs: &StdMutex<Vec<LaunchSpecWire>>,
        live_tabs: &StdMutex<BTreeMap<String, TabMetaWire>>,
    ) -> Option<RpcResponse> {
        match hello {
            Some(ClientHello::Rpc(RpcRequest::Ping)) => Some(RpcResponse::Pong {
                protocol_version: Some(beamshift_contracts::PROTOCOL_VERSION),
                daemon_pid: std::process::id(),
                capabilities: Some(DaemonCapabilities::current_daemon().to_wire()),
                build_hash: Some(beamshift_server::build_info::DAEMON_BUILD_HASH.to_owned()),
            }),
            Some(ClientHello::Rpc(RpcRequest::OpenTab { tab_id, spec, .. })) => {
                let spec = *spec;
                if let Ok(mut guard) = opened_specs.lock() {
                    guard.push(spec.clone());
                }
                let (owner, kind, label) = match spec {
                    LaunchSpecWire::HostCommand { owner, label, .. } => {
                        (owner, TabKindWire::Local, label)
                    }
                    LaunchSpecWire::LaunchVm { owner, label, .. }
                    | LaunchSpecWire::AttachVm { owner, label, .. } => {
                        (owner, TabKindWire::Vm, label)
                    }
                    LaunchSpecWire::LocalShell {
                        project_id, label, ..
                    } => (
                        TabOwnerWire::Project { project_id },
                        TabKindWire::Local,
                        label,
                    ),
                };
                let meta = TabMetaWire {
                    id: tab_id.clone(),
                    owner,
                    kind,
                    label,
                    entrypoint: None,
                    vm_id: None,
                    workdir: None,
                    title: None,
                    state: TabStateWire::Running,
                    created_at: 1,
                };
                if let Ok(mut guard) = live_tabs.lock() {
                    drop(guard.insert(tab_id, meta.clone()));
                }
                Some(RpcResponse::OpenedTab(meta))
            }
            Some(ClientHello::Rpc(RpcRequest::ListTabs { project_id })) => {
                let tabs = live_tabs
                    .lock()
                    .ok()
                    .map(|guard| {
                        guard
                            .values()
                            .filter(|meta| {
                                project_id.as_deref().is_none_or(|pid| {
                                    matches!(
                                        &meta.owner,
                                        TabOwnerWire::Project { project_id: owner_pid }
                                            if owner_pid == pid
                                    )
                                })
                            })
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default();
                Some(RpcResponse::Tabs(tabs))
            }
            Some(ClientHello::Rpc(RpcRequest::GetTab { tab_id })) => {
                let found = live_tabs
                    .lock()
                    .ok()
                    .and_then(|guard| guard.get(&tab_id).cloned());
                Some(RpcResponse::Tab(found))
            }
            Some(ClientHello::Rpc(RpcRequest::CloseTab { tab_id })) => {
                let removed = live_tabs
                    .lock()
                    .is_ok_and(|mut guard| guard.remove(&tab_id).is_some());
                Some(RpcResponse::Closed(removed))
            }
            _ => None,
        }
    }

    async fn connect_recording_daemon(
        data_dir: &Path,
        shutdown: CancellationToken,
        opened_specs: Arc<StdMutex<Vec<LaunchSpecWire>>>,
    ) -> Result<(Arc<DaemonClient>, tokio::task::JoinHandle<()>), Box<dyn Error>> {
        let run_dir = RunDirectory::new(data_dir);
        run_dir.create()?;
        let listener = UnixListener::bind(run_dir.socket_path())?;
        let live_tabs = Arc::new(StdMutex::new(BTreeMap::<String, TabMetaWire>::new()));
        let task = tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    () = shutdown.cancelled() => break,
                    res = listener.accept() => res,
                };
                let Ok((mut stream, _)) = accepted else {
                    break;
                };
                let (read_half, write_half) = stream.split();
                let mut reader = FrameReader::new(read_half);
                let mut writer = FrameWriter::new(write_half);
                let hello = reader.read::<ClientHello>().await.ok().flatten();
                let response = handle_recording_daemon_request(hello, &opened_specs, &live_tabs);
                if let Some(resp) = response
                    && let Err(err) = writer.write(&resp).await
                {
                    eprintln!("fake daemon write failed: {err}");
                }
            }
        });
        let client = DaemonClient::connect_or_spawn(
            data_dir.to_path_buf(),
            PathBuf::from("/nonexistent/beamshift-daemon"),
            VmToolchainWire {
                agentic_vm_flake: Some(String::from("github:test/beamshift")),
                vm_flake_attr: None,
                launcher_bin: None,
                attach_bin: None,
                manager_bin: None,
                nix_bin: PathBuf::from("nix"),
            },
        )
        .await?;
        Ok((Arc::new(client), task))
    }

    fn new_local_project(id: &str, name: &str, dir: &Path) -> NewProject {
        NewProject {
            id: ProjectId::new(id),
            name: String::from(name),
            root_path: dir.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        }
    }

    async fn read_error_body(
        response: axum::response::Response,
    ) -> Result<(StatusCode, ApiErrorResponse), Box<dyn Error>> {
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 64 * 1024).await?;
        let parsed: ApiErrorResponse = serde_json::from_slice(&bytes)?;
        Ok((status, parsed))
    }

    fn unauthenticated_cc() -> HarnessAuthStatus {
        HarnessAuthStatus::Unauthenticated {
            detail: String::from("Claude Code is not signed in."),
            provider: None,
            login_args: Some(vec![String::from("auth"), String::from("login")]),
        }
    }

    #[tokio::test]
    async fn unauthenticated_harness_blocks_terminal_vm_launch_before_daemon_open_tab()
    -> Result<(), Box<dyn Error>> {
        let fixture =
            AuthTestFixture::new("beamshift-auth-term", false, unauthenticated_cc()).await?;
        let project = fixture.context.store.create_project(&new_local_project(
            "p-auth-term",
            "Auth Proj",
            &fixture.project_dir,
        ))?;
        let session = owner_session(&fixture.context.store)?;

        let result = open_tab(
            session,
            State(Arc::clone(&fixture.context)),
            AxumPath(project.id.as_str().to_owned()),
            Json(OpenTabRequest::Launch {
                entrypoint: Some(String::from("cc")),
                worktree_id: None,
                branch: None,
                create_worktree: false,
                cols: 100,
                rows: 30,
            }),
        )
        .await;
        assert!(result.is_err());
        if let Err(err) = result {
            let (status, body) = read_error_body(err.into_response()).await?;
            assert_eq!(status, StatusCode::PRECONDITION_REQUIRED);
            assert_eq!(body.code, "harness_auth_required");
            match body.details {
                Some(ApiErrorDetails::HarnessAuthRequired(details)) => {
                    assert_eq!(details.harness.as_str(), "cc");
                    assert_eq!(details.display_name, "Claude Code");
                    assert_eq!(
                        details.login_command.as_deref(),
                        Some("nix run github:test/beamshift#harness-cc -- auth login")
                    );
                    assert!(details.can_run_host_login);
                }
                other => return Err(format!("unexpected details: {other:?}").into()),
            }
        }
        assert_eq!(fixture.auth_checks.load(Ordering::SeqCst), 1);
        assert!(fixture.opened_specs.lock().is_ok_and(|g| g.is_empty()));
        fixture.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn unauthenticated_harness_blocks_cold_headless_send_before_vm_boot()
    -> Result<(), Box<dyn Error>> {
        let fixture =
            AuthTestFixture::new("beamshift-auth-headless", false, unauthenticated_cc()).await?;
        let project = fixture.context.store.create_project(&new_local_project(
            "p-auth-headless",
            "Headless Auth",
            &fixture.project_dir,
        ))?;
        let cc = HarnessId::parse("cc")?;
        assert!(fixture.context.store.replace_harness_models_if_allowed(
            &cc,
            CatalogWriteGate::Unconditional,
            &[CatalogModel {
                harness: cc.clone(),
                id: String::from("claude-sonnet-4-5"),
                name: String::from("Claude Sonnet 4.5"),
                provider: None,
                context: None,
                default_effort: ReasoningEffort::Medium,
                supported_efforts: vec![ReasoningEffort::Medium],
            }],
        )?);
        let session = owner_session(&fixture.context.store)?;

        let result = send_message(
            session,
            State(Arc::clone(&fixture.context)),
            AxumPath(project.id.as_str().to_owned()),
            Json(SendManagerMessageRequest {
                conversation_id: None,
                content: String::from("hello"),
                attachment_ids: Vec::new(),
                harness: Some(cc),
                model: Some(String::from("claude-sonnet-4-5")),
                reasoning_effort: Some(ReasoningEffortLevel::Medium),
                delivery_mode: MessageDeliveryMode::Queue,
                draft_target_id: None,
                draft_revision: None,
            }),
        )
        .await;
        assert!(result.is_err());
        if let Err(err) = result {
            let (status, body) = read_error_body(err.into_response()).await?;
            assert_eq!(status, StatusCode::PRECONDITION_REQUIRED);
            assert_eq!(body.code, "harness_auth_required");
            match body.details {
                Some(ApiErrorDetails::HarnessAuthRequired(details)) => {
                    assert_eq!(details.harness.as_str(), "cc");
                    assert_eq!(
                        details.login_command.as_deref(),
                        Some("nix run github:test/beamshift#harness-cc -- auth login")
                    );
                    assert!(details.can_run_host_login);
                }
                other => return Err(format!("unexpected details: {other:?}").into()),
            }
        }
        assert_eq!(fixture.auth_checks.load(Ordering::SeqCst), 1);
        let convs = fixture.context.store.list_conversations(&project.id)?;
        assert!(convs.is_empty());
        fixture.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn unconsented_nonfree_harness_fails_with_consent_before_auth_check()
    -> Result<(), Box<dyn Error>> {
        let fixture =
            AuthTestFixture::new("beamshift-auth-consent", true, unauthenticated_cc()).await?;
        let project = fixture.context.store.create_project(&new_local_project(
            "p-auth-consent",
            "Consent First",
            &fixture.project_dir,
        ))?;
        let session = owner_session(&fixture.context.store)?;

        let term_res = open_tab(
            session.clone(),
            State(Arc::clone(&fixture.context)),
            AxumPath(project.id.as_str().to_owned()),
            Json(OpenTabRequest::Launch {
                entrypoint: Some(String::from("cc")),
                worktree_id: None,
                branch: None,
                create_worktree: false,
                cols: 100,
                rows: 30,
            }),
        )
        .await;
        assert!(term_res.is_err());
        if let Err(err) = term_res {
            let (status, body) = read_error_body(err.into_response()).await?;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(body.code, "harness_consent_required");
        }

        let check_res = check_auth(
            session.clone(),
            State(Arc::clone(&fixture.context)),
            AxumPath(String::from("cc")),
            Some(Json(HarnessAuthCheckRequest::default())),
        )
        .await;
        assert!(check_res.is_err());
        if let Err(err) = check_res {
            let (status, body) = read_error_body(err.into_response()).await?;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(body.code, "harness_consent_required");
        }

        assert_eq!(fixture.auth_checks.load(Ordering::SeqCst), 0);
        fixture.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn host_login_route_enforces_permission_and_consent_and_opens_host_command_tab()
    -> Result<(), Box<dyn Error>> {
        let fixture =
            AuthTestFixture::new("beamshift-auth-login-route", true, unauthenticated_cc()).await?;
        let owner = owner_session(&fixture.context.store)?;

        let unconsented = start_host_login(
            owner.clone(),
            State(Arc::clone(&fixture.context)),
            AxumPath(String::from("cc")),
            Json(StartHarnessLoginRequest {
                provider: None,
                cols: 100,
                rows: 30,
            }),
        )
        .await;
        assert!(unconsented.is_err());
        if let Err(err) = unconsented {
            let (status, body) = read_error_body(err.into_response()).await?;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(body.code, "harness_consent_required");
        }

        let cc = HarnessId::parse("cc")?;
        drop(
            fixture
                .context
                .harnesses
                .set_consent(&fixture.context.store, &cc, true)?,
        );

        let zero_perm_role = fixture.context.store.create_role("ZeroPerms")?;
        let zero_perm_session = session_for_role(&fixture.context.store, zero_perm_role.id)?;

        let zero_perm_check = check_auth(
            zero_perm_session,
            State(Arc::clone(&fixture.context)),
            AxumPath(String::from("cc")),
            Some(Json(HarnessAuthCheckRequest::default())),
        )
        .await;
        assert!(zero_perm_check.is_err());
        if let Err(err) = zero_perm_check {
            let (status, _) = read_error_body(err.into_response()).await?;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }

        let limited_role = fixture.context.store.create_role("ScratchOnly")?;
        drop(
            fixture
                .context
                .store
                .append_permission_event(&AppendPermissionEventSpec {
                    role_id: limited_role.id,
                    scope: PermissionScope::Global,
                    permission: Permission::HostScratchUse,
                    event_type: LedgerEventType::Granted,
                    actor_link_id: None,
                })?,
        );
        let limited_session = session_for_role(&fixture.context.store, limited_role.id)?;
        let forbidden = start_host_login(
            limited_session.clone(),
            State(Arc::clone(&fixture.context)),
            AxumPath(String::from("cc")),
            Json(StartHarnessLoginRequest {
                provider: None,
                cols: 100,
                rows: 30,
            }),
        )
        .await;
        assert!(forbidden.is_err());
        if let Err(err) = forbidden {
            let (status, _) = read_error_body(err.into_response()).await?;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }

        let checked = check_auth(
            limited_session,
            State(Arc::clone(&fixture.context)),
            AxumPath(String::from("cc")),
            Some(Json(HarnessAuthCheckRequest::default())),
        )
        .await
        .map_err(|err| format!("{}: {}", err.error_code(), err.message()))?;
        assert_eq!(checked.0.state, HarnessAuthStateWire::Unauthenticated);
        assert!(!checked.0.can_run_host_login);
        fixture.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn host_login_route_opens_host_command_tab_for_owner() -> Result<(), Box<dyn Error>> {
        let fixture =
            AuthTestFixture::new("beamshift-auth-login-owner", false, unauthenticated_cc()).await?;
        let owner = owner_session(&fixture.context.store)?;
        let cc = HarnessId::parse("cc")?;

        let (status, Json(opened)) = start_host_login(
            owner,
            State(Arc::clone(&fixture.context)),
            AxumPath(String::from("cc")),
            Json(StartHarnessLoginRequest {
                provider: None,
                cols: 100,
                rows: 30,
            }),
        )
        .await
        .map_err(|err| format!("{}: {}", err.error_code(), err.message()))?;
        assert_eq!(status, StatusCode::CREATED);
        assert!(!opened.id.is_empty());

        let specs = fixture
            .opened_specs
            .lock()
            .map_or_else(|_| Vec::new(), |g| g.clone());
        assert_eq!(specs.len(), 1);
        match &specs[0] {
            LaunchSpecWire::HostCommand {
                owner,
                program,
                args,
                env,
                ..
            } => {
                assert_eq!(*owner, TabOwnerWire::HostLogin { harness: cc });
                assert_eq!(program, Path::new("nix"));
                assert_eq!(
                    args,
                    &vec![
                        String::from("run"),
                        String::from("github:test/beamshift#harness-cc"),
                        String::from("--"),
                        String::from("auth"),
                        String::from("login"),
                    ]
                );
                assert!(env.is_empty());
            }
            other => return Err(format!("expected HostCommand, got {other:?}").into()),
        }
        fixture.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn host_login_route_sets_force_file_token_storage_env_for_agy()
    -> Result<(), Box<dyn Error>> {
        let layer = Arc::new(beamshift_harnesses::load_harness_layer(
            HarnessManifest::default(),
        )?);
        let fixture = AuthTestFixture::with_policy(
            "beamshift-auth-login-agy",
            Arc::new(HarnessPolicy::new(layer)),
        )
        .await?;
        let owner = owner_session(&fixture.context.store)?;
        let agy = HarnessId::parse("agy")?;
        drop(
            fixture
                .context
                .harnesses
                .set_consent(&fixture.context.store, &agy, true)?,
        );

        let (status, Json(opened)) = start_host_login(
            owner,
            State(Arc::clone(&fixture.context)),
            AxumPath(String::from("agy")),
            Json(StartHarnessLoginRequest {
                provider: None,
                cols: 100,
                rows: 30,
            }),
        )
        .await
        .map_err(|err| format!("{}: {}", err.error_code(), err.message()))?;
        assert_eq!(status, StatusCode::CREATED);
        assert!(!opened.id.is_empty());

        let specs = fixture
            .opened_specs
            .lock()
            .map_or_else(|_| Vec::new(), |guard| guard.clone());
        assert_eq!(specs.len(), 1);
        match &specs[0] {
            LaunchSpecWire::HostCommand {
                owner,
                program,
                args,
                env,
                ..
            } => {
                assert_eq!(*owner, TabOwnerWire::HostLogin { harness: agy });
                assert_eq!(program, Path::new("nix"));
                assert_eq!(
                    args,
                    &vec![
                        String::from("run"),
                        String::from("github:test/beamshift#harness-agy"),
                        String::from("--"),
                        String::from("login"),
                    ]
                );
                assert_eq!(
                    env,
                    &vec![(
                        String::from("AGY_CLI_FORCE_FILE_TOKEN_STORAGE"),
                        String::from("1"),
                    )]
                );
            }
            other => return Err(format!("expected HostCommand, got {other:?}").into()),
        }

        fixture.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn check_auth_rejects_flag_model_and_pi_login_requires_provider()
    -> Result<(), Box<dyn Error>> {
        let fixture =
            AuthTestFixture::new("beamshift-auth-pi-validation", false, unauthenticated_cc())
                .await?;
        let owner = owner_session(&fixture.context.store)?;

        let bad_model = check_auth(
            owner.clone(),
            State(Arc::clone(&fixture.context)),
            AxumPath(String::from("pi")),
            Some(Json(HarnessAuthCheckRequest {
                provider: None,
                model: Some(String::from("--json")),
            })),
        )
        .await;
        assert!(bad_model.is_err());
        if let Err(err) = bad_model {
            let (status, body) = read_error_body(err.into_response()).await?;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(body.code, "invalid_model");
        }

        let missing_provider = start_host_login(
            owner.clone(),
            State(Arc::clone(&fixture.context)),
            AxumPath(String::from("pi")),
            Json(StartHarnessLoginRequest {
                provider: None,
                cols: 100,
                rows: 30,
            }),
        )
        .await;
        assert!(missing_provider.is_err());
        if let Err(err) = missing_provider {
            let (status, body) = read_error_body(err.into_response()).await?;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(body.code, "provider_required");
        }

        let (status, _) = start_host_login(
            owner,
            State(Arc::clone(&fixture.context)),
            AxumPath(String::from("pi")),
            Json(StartHarnessLoginRequest {
                provider: Some(String::from("my gw")),
                cols: 100,
                rows: 30,
            }),
        )
        .await
        .map_err(|err| format!("{}: {}", err.error_code(), err.message()))?;
        assert_eq!(status, StatusCode::CREATED);

        let specs = fixture
            .opened_specs
            .lock()
            .map_or_else(|_| Vec::new(), |g| g.clone());
        assert_eq!(specs.len(), 1);
        match &specs[0] {
            LaunchSpecWire::HostCommand { args, .. } => {
                assert_eq!(
                    args,
                    &vec![
                        String::from("run"),
                        String::from("github:test/beamshift#harness-pi"),
                        String::from("--"),
                        String::from("auth"),
                        String::from("login"),
                        String::from("my gw"),
                    ]
                );
            }
            other => return Err(format!("expected HostCommand, got {other:?}").into()),
        }
        fixture.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn host_login_tab_enforces_rbac_and_denies_check_tab_paths() -> Result<(), Box<dyn Error>>
    {
        let fixture =
            AuthTestFixture::new("beamshift-auth-tab-rbac", false, unauthenticated_cc()).await?;
        let owner = owner_session(&fixture.context.store)?;
        let (_, Json(opened)) = start_host_login(
            owner.clone(),
            State(Arc::clone(&fixture.context)),
            AxumPath(String::from("cc")),
            Json(StartHarnessLoginRequest {
                provider: None,
                cols: 100,
                rows: 30,
            }),
        )
        .await
        .map_err(|err| format!("{}: {}", err.error_code(), err.message()))?;

        let tab: TabMeta = fixture
            .context
            .daemon
            .get_tab(&beamshift_core::terminal::TabId::new(opened.id.clone()))
            .await?
            .ok_or("missing host login tab")?;

        let limited_role = fixture.context.store.create_role("ScratchNoManage")?;
        drop(
            fixture
                .context
                .store
                .append_permission_event(&AppendPermissionEventSpec {
                    role_id: limited_role.id,
                    scope: PermissionScope::Global,
                    permission: Permission::HostScratchUse,
                    event_type: LedgerEventType::Granted,
                    actor_link_id: None,
                })?,
        );
        let limited = session_for_role(&fixture.context.store, limited_role.id)?;

        assert!(limited.require_tab_access(&tab).is_err());
        assert!(!limited.can_read_tab(&tab));
        assert!(owner.require_tab_access(&tab).is_ok());

        let close_denied = close_tab(
            limited.clone(),
            State(Arc::clone(&fixture.context)),
            AxumPath(opened.id.clone()),
        )
        .await;
        assert!(close_denied.is_err());
        if let Err(err) = close_denied {
            let (status, _) = read_error_body(err.into_response()).await?;
            assert_eq!(status, StatusCode::NOT_FOUND);
        }

        let upload_req = Request::builder()
            .header("x-beamshift-filename", "note.txt")
            .body(Body::from("hello"))?;
        let upload_denied = upload_attachment(
            limited,
            State(Arc::clone(&fixture.context)),
            AxumPath(opened.id.clone()),
            upload_req,
        )
        .await;
        assert!(upload_denied.is_err());
        if let Err(err) = upload_denied {
            let (status, _) = read_error_body(err.into_response()).await?;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }

        let check_paths_resp = check_tab_paths(
            owner.clone(),
            State(Arc::clone(&fixture.context)),
            AxumPath(opened.id.clone()),
            Json(CheckPathsRequest {
                paths: vec![String::from("/etc/hosts")],
            }),
        )
        .await;
        assert_eq!(check_paths_resp.status(), StatusCode::FORBIDDEN);

        let closed = close_tab(
            owner,
            State(Arc::clone(&fixture.context)),
            AxumPath(opened.id),
        )
        .await
        .map_err(|err| format!("{}: {}", err.error_code(), err.message()))?;
        assert_eq!(closed, StatusCode::NO_CONTENT);

        fixture.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn server_auth_check_passes_expected_command_and_unknown_does_not_block_launch()
    -> Result<(), Box<dyn Error>> {
        let local_fixture = AuthTestFixture::with_options(
            "beamshift-auth-local-cmd",
            false,
            HarnessAuthStatus::Unknown {
                reason: String::from("nix eval failed"),
            },
            HarnessAuthStatus::Authenticated,
            true,
        )
        .await?;
        let project = local_fixture
            .context
            .store
            .create_project(&new_local_project(
                "p-auth-unknown",
                "Unknown Ok",
                &local_fixture.project_dir,
            ))?;
        let owner = owner_session(&local_fixture.context.store)?;
        let (status, _) = open_tab(
            owner,
            State(Arc::clone(&local_fixture.context)),
            AxumPath(project.id.as_str().to_owned()),
            Json(OpenTabRequest::Launch {
                entrypoint: Some(String::from("cc")),
                worktree_id: None,
                branch: None,
                create_worktree: false,
                cols: 100,
                rows: 30,
            }),
        )
        .await
        .map_err(|err| format!("{}: {}", err.error_code(), err.message()))?;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(
            local_fixture
                .opened_specs
                .lock()
                .map_or(0, |specs| specs.len()),
            1
        );
        let local_invocations = local_fixture
            .cc_invocations
            .lock()
            .map_or_else(|_| Vec::new(), |guard| guard.clone());
        assert_eq!(
            local_invocations,
            vec![(
                local_fixture.fake_cc_bin.as_os_str().to_os_string(),
                Vec::new()
            )]
        );
        local_fixture.shutdown().await;

        let flake_fixture = AuthTestFixture::with_options(
            "beamshift-auth-flake-cmd",
            false,
            HarnessAuthStatus::Authenticated,
            HarnessAuthStatus::Authenticated,
            false,
        )
        .await?;
        let owner = owner_session(&flake_fixture.context.store)?;
        let resp = check_auth(
            owner,
            State(Arc::clone(&flake_fixture.context)),
            AxumPath(String::from("cc")),
            Some(Json(HarnessAuthCheckRequest::default())),
        )
        .await
        .map_err(|err| format!("{}: {}", err.error_code(), err.message()))?;
        assert_eq!(resp.0.state, HarnessAuthStateWire::Authenticated);
        let flake_invocations = flake_fixture
            .cc_invocations
            .lock()
            .map_or_else(|_| Vec::new(), |guard| guard.clone());
        assert_eq!(
            flake_invocations,
            vec![(
                OsString::from("nix"),
                vec![
                    OsString::from("run"),
                    OsString::from("github:test/beamshift#harness-cc"),
                    OsString::from("--"),
                ],
            )]
        );
        flake_fixture.shutdown().await;
        Ok(())
    }

    fn queue_message_request(
        conv_id: ConversationId,
        content: &str,
        harness: Option<HarnessId>,
        model: Option<&str>,
    ) -> SendManagerMessageRequest {
        SendManagerMessageRequest {
            conversation_id: Some(conv_id.as_i64()),
            content: content.to_owned(),
            attachment_ids: Vec::new(),
            harness,
            model: model.map(str::to_owned),
            reasoning_effort: model.map(|_| ReasoningEffortLevel::Medium),
            delivery_mode: MessageDeliveryMode::Queue,
            draft_target_id: None,
            draft_revision: None,
        }
    }

    fn seed_cc_and_pi_catalog(
        store: &SqliteStore,
        cc: &HarnessId,
        pi: &HarnessId,
    ) -> Result<(), Box<dyn Error>> {
        assert!(store.replace_harness_models_if_allowed(
            cc,
            CatalogWriteGate::Unconditional,
            &[CatalogModel {
                harness: cc.clone(),
                id: String::from("claude-sonnet-4-5"),
                name: String::from("Claude Sonnet 4.5"),
                provider: None,
                context: None,
                default_effort: ReasoningEffort::Medium,
                supported_efforts: vec![ReasoningEffort::Medium],
            }],
        )?);
        assert!(store.replace_harness_models_if_allowed(
            pi,
            CatalogWriteGate::Unconditional,
            &[CatalogModel {
                harness: pi.clone(),
                id: String::from("anthropic/claude-sonnet-4-5"),
                name: String::from("Pi Claude"),
                provider: Some(String::from("anthropic")),
                context: None,
                default_effort: ReasoningEffort::Medium,
                supported_efforts: vec![ReasoningEffort::Medium],
            }],
        )?);
        Ok(())
    }

    async fn assert_queued_send_created(
        session: &crate::auth::AuthenticatedSession,
        context: &Arc<ServerContext>,
        project_id: &ProjectId,
        conv_id: ConversationId,
        body: &str,
    ) -> Result<(), Box<dyn Error>> {
        let (status, _) = send_message(
            session.clone(),
            State(Arc::clone(context)),
            AxumPath(project_id.as_str().to_owned()),
            Json(queue_message_request(conv_id, body, None, None)),
        )
        .await
        .map_err(|err| format!("send '{body}' failed: {err:?}"))?;
        assert_eq!(status, StatusCode::CREATED);
        Ok(())
    }

    #[tokio::test]
    async fn stale_or_evicting_vm_checks_auth_and_warm_vm_harness_switch_checks_auth()
    -> Result<(), Box<dyn Error>> {
        let fixture = AuthTestFixture::with_options(
            "beamshift-auth-vm-states",
            false,
            HarnessAuthStatus::Authenticated,
            HarnessAuthStatus::Unauthenticated {
                detail: String::from("Pi is not signed in."),
                provider: Some(String::from("anthropic")),
                login_args: Some(vec![
                    String::from("auth"),
                    String::from("login"),
                    String::from("anthropic"),
                ]),
            },
            true,
        )
        .await?;
        let project = fixture.context.store.create_project(&new_local_project(
            "p-auth-vm-states",
            "VM States",
            &fixture.project_dir,
        ))?;
        let cc = HarnessId::parse("cc")?;
        let pi = HarnessId::parse("pi")?;
        seed_cc_and_pi_catalog(&fixture.context.store, &cc, &pi)?;

        let (conv, _) = fixture
            .context
            .store
            .create_conversation_with_blocks_for_kind(
                &project.id,
                ConversationKind::Manager,
                None,
                &[config_block(ConversationConfig {
                    harness: cc,
                    model: String::from("claude-sonnet-4-5"),
                    reasoning_effort: ReasoningEffort::Medium,
                })],
            )?;
        let conv_id: ConversationId = conv.id;
        let owner = owner_session(&fixture.context.store)?;

        insert_evicting_vm(
            &fixture.context.manager_vms,
            conv_id,
            VmId::parse("vm-evicting")?,
        )
        .await;
        assert!(!fixture.context.manager_vms.has_live_vm(conv_id).await);
        assert_queued_send_created(&owner, &fixture.context, &project.id, conv_id, "evicting")
            .await?;
        assert_eq!(fixture.auth_checks.load(Ordering::SeqCst), 1);

        insert_tracked_vm(&fixture.context.manager_vms, conv_id, false).await;
        assert!(!fixture.context.manager_vms.has_live_vm(conv_id).await);
        assert_queued_send_created(&owner, &fixture.context, &project.id, conv_id, "stale").await?;
        assert_eq!(fixture.auth_checks.load(Ordering::SeqCst), 2);

        insert_booting_vm(&fixture.context.manager_vms, conv_id).await;
        assert!(fixture.context.manager_vms.has_live_vm(conv_id).await);
        assert_queued_send_created(&owner, &fixture.context, &project.id, conv_id, "warm").await?;
        assert_eq!(fixture.auth_checks.load(Ordering::SeqCst), 2);

        let switched = send_message(
            owner,
            State(Arc::clone(&fixture.context)),
            AxumPath(project.id.as_str().to_owned()),
            Json(queue_message_request(
                conv_id,
                "switch to pi",
                Some(pi),
                Some("anthropic/claude-sonnet-4-5"),
            )),
        )
        .await;
        assert!(switched.is_err());
        if let Err(err) = switched {
            let (status, body) = read_error_body(err.into_response()).await?;
            assert_eq!(status, StatusCode::PRECONDITION_REQUIRED);
            assert_eq!(body.code, "harness_auth_required");
        }
        assert_eq!(fixture.pi_checks.load(Ordering::SeqCst), 1);

        fixture.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn catalog_discovery_skips_vm_boot_when_all_allowed_harnesses_unauthenticated()
    -> Result<(), Box<dyn Error>> {
        let fixture =
            AuthTestFixture::new("beamshift-auth-discovery", false, unauthenticated_cc()).await?;
        let report = fixture.context.manager_vms.refresh_catalog().await?;
        assert_eq!(report.updated_harnesses, 0);
        assert_eq!(report.errors.len(), 2);
        assert_eq!(fixture.auth_checks.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.pi_checks.load(Ordering::SeqCst), 1);
        fixture.shutdown().await;
        Ok(())
    }
}
