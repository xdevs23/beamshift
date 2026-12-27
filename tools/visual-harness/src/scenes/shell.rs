// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;

use beamshift_contracts::{
    AccessLinkDto, AccessNamespaceDto, AccessPermissionDto, AccessSchemaDto, BoardSnapshot,
    DashboardSnapshot, EffectivePermissionsDto, ExplicitGrantsDto, GitHeadState, GitRepoSnapshot,
    GitRepoStatus, GitStatusResponse, HarnessConsentEntryDto, HarnessConsentResponse, HarnessId,
    HeadlessSessionSummary, HostCommandSnapshotRecord, HostCpuVitals, HostDiskVitals,
    HostMemoryVitals, HostNetworkVitals, HostSystemPill, HostTlsStatusDto, HostVitalsSnapshot,
    ManagerCatalogResponse, ManagerHarnessDto, ManagerModelDto, MeResponse,
    PermissionTargetKindWire, ProjectRecord, ProjectSourceKindWire, ReasoningEffortLevel,
    RoleSummaryDto, StatusBuckets, TabSummary, VitalsSourceWire, VmCatalogResponse,
    VoiceStatusResponse, WorkspaceAttentionSummary,
};

use crate::error::{HarnessError, HarnessResult};
use crate::receipt::{FIXED_CLOCK_START_MS, ThemeChoice, VariantConfig};
use crate::server::{FixturePolicy, ResponseFixture};

pub const PROJECT_ID: &str = "proj-1";
pub const PROJECT_NAME: &str = "Beamshift";

pub fn standard_variants() -> Vec<VariantConfig> {
    vec![
        VariantConfig {
            name: String::from("desktop-dark"),
            width: 1440,
            height: 900,
            locale: String::from("en-US"),
            theme: ThemeChoice::Dark,
        },
        VariantConfig {
            name: String::from("desktop-light"),
            width: 1440,
            height: 900,
            locale: String::from("en-US"),
            theme: ThemeChoice::Light,
        },
        VariantConfig {
            name: String::from("mobile-dark"),
            width: 390,
            height: 844,
            locale: String::from("en-US"),
            theme: ThemeChoice::Dark,
        },
    ]
}

pub fn harness_id(raw: &str) -> HarnessResult<HarnessId> {
    HarnessId::parse(raw)
        .map_err(|err| HarnessError::fixture(format!("invalid harness id {raw:?}: {err}")))
}

const ACCESS_NAMESPACES: &[(i64, Option<i64>, &str)] = &[
    (1, None, "projects"),
    (2, None, "host"),
    (3, Some(2), "dashboard"),
    (4, Some(2), "commands"),
    (5, Some(2), "fs"),
    (6, Some(2), "scratch"),
    (7, Some(2), "harnesses"),
    (8, Some(2), "network"),
    (9, None, "access"),
    (10, Some(9), "roles"),
    (11, Some(9), "links"),
    (12, None, "project"),
    (13, Some(12), "board"),
    (14, Some(12), "vm"),
    (15, Some(12), "shell"),
    (16, Some(12), "manager"),
    (17, Some(12), "files"),
    (18, Some(12), "worktrees"),
];

const ACCESS_PERMISSIONS: &[(i64, i64, &str, Option<PermissionTargetKindWire>)] = &[
    (1, 1, "create", None),
    (2, 3, "read", None),
    (3, 4, "read", None),
    (4, 4, "decide", None),
    (5, 5, "browse", None),
    (6, 5, "mkdir", None),
    (7, 6, "use", None),
    (8, 7, "manage", None),
    (9, 8, "read", None),
    (10, 10, "read", None),
    (11, 10, "write", None),
    (12, 11, "read", None),
    (13, 11, "write", None),
    (14, 12, "update", Some(PermissionTargetKindWire::Project)),
    (15, 12, "delete", Some(PermissionTargetKindWire::Project)),
    (16, 13, "read", Some(PermissionTargetKindWire::Project)),
    (17, 13, "write", Some(PermissionTargetKindWire::Project)),
    (18, 13, "decide", Some(PermissionTargetKindWire::Project)),
    (19, 14, "read", Some(PermissionTargetKindWire::Project)),
    (20, 14, "use", Some(PermissionTargetKindWire::Project)),
    (21, 14, "stop", Some(PermissionTargetKindWire::Project)),
    (22, 15, "local", Some(PermissionTargetKindWire::Project)),
    (23, 16, "read", Some(PermissionTargetKindWire::Project)),
    (24, 17, "read", Some(PermissionTargetKindWire::Project)),
    (25, 18, "read", Some(PermissionTargetKindWire::Project)),
    (26, 18, "write", Some(PermissionTargetKindWire::Project)),
];

pub fn full_access_me() -> MeResponse {
    let namespaces: Vec<AccessNamespaceDto> = ACCESS_NAMESPACES
        .iter()
        .map(|&(id, parent_id, name)| AccessNamespaceDto {
            id,
            parent_id,
            name: name.to_owned(),
        })
        .collect();
    let permissions: Vec<AccessPermissionDto> = ACCESS_PERMISSIONS
        .iter()
        .map(
            |&(id, namespace_id, name, target_kind)| AccessPermissionDto {
                id,
                namespace_id,
                name: name.to_owned(),
                target_kind,
            },
        )
        .collect();
    let all_ids: Vec<i64> = permissions.iter().map(|p| p.id).collect();

    MeResponse {
        link_id: 1,
        label: Some(String::from("Owner")),
        role_id: 1,
        role_name: String::from("Owner"),
        effective: EffectivePermissionsDto {
            global_permission_ids: all_ids,
            project_permission_ids: BTreeMap::new(),
        },
        schema: AccessSchemaDto {
            namespaces,
            permissions,
            implications: Vec::new(),
        },
    }
}

pub fn default_projects() -> Vec<ProjectRecord> {
    vec![ProjectRecord {
        id: String::from(PROJECT_ID),
        name: String::from(PROJECT_NAME),
        root_path: String::from("/workspace/beamshift"),
        source_kind: ProjectSourceKindWire::Local,
        remote_url: None,
        git_backed: true,
        created_at: FIXED_CLOCK_START_MS - 86_400_000,
        updated_at: FIXED_CLOCK_START_MS - 3_600_000,
    }]
}

pub fn default_harness_consent() -> HarnessResult<HarnessConsentResponse> {
    Ok(HarnessConsentResponse {
        harnesses: vec![
            HarnessConsentEntryDto {
                harness: harness_id("agy")?,
                allowed: true,
                nonfree: true,
                display_name: String::from("Antigravity"),
                short_label: String::from("AGY"),
                vendor: Some(String::from("Google")),
                package_name: String::from("antigravity-cli"),
                accent_css_var: String::from("--info"),
                updated_at: Some(FIXED_CLOCK_START_MS - 10_000),
            },
            HarnessConsentEntryDto {
                harness: harness_id("cc")?,
                allowed: true,
                nonfree: true,
                display_name: String::from("Claude Code"),
                short_label: String::from("CC"),
                vendor: Some(String::from("Anthropic")),
                package_name: String::from("claude-code"),
                accent_css_var: String::from("--warn"),
                updated_at: Some(FIXED_CLOCK_START_MS - 10_000),
            },
            HarnessConsentEntryDto {
                harness: harness_id("codex")?,
                allowed: true,
                nonfree: true,
                display_name: String::from("Codex"),
                short_label: String::from("CDX"),
                vendor: Some(String::from("OpenAI")),
                package_name: String::from("codex"),
                accent_css_var: String::from("--done"),
                updated_at: Some(FIXED_CLOCK_START_MS - 10_000),
            },
            HarnessConsentEntryDto {
                harness: harness_id("pi")?,
                allowed: true,
                nonfree: false,
                display_name: String::from("Pi"),
                short_label: String::from("PI"),
                vendor: None,
                package_name: String::from("pi-agent"),
                accent_css_var: String::from("--review"),
                updated_at: None,
            },
        ],
    })
}

fn default_catalog_harnesses(
    agy: &HarnessId,
    cc: &HarnessId,
    codex: &HarnessId,
    pi: &HarnessId,
) -> Vec<ManagerHarnessDto> {
    vec![
        ManagerHarnessDto {
            id: agy.clone(),
            display_name: String::from("Antigravity"),
            short_label: String::from("AGY"),
            vendor: Some(String::from("Google")),
            package_name: String::from("antigravity-cli"),
            accent_css_var: String::from("--info"),
            nonfree: true,
            allowed: true,
            commands: Vec::new(),
        },
        ManagerHarnessDto {
            id: cc.clone(),
            display_name: String::from("Claude Code"),
            short_label: String::from("CC"),
            vendor: Some(String::from("Anthropic")),
            package_name: String::from("claude-code"),
            accent_css_var: String::from("--warn"),
            nonfree: true,
            allowed: true,
            commands: Vec::new(),
        },
        ManagerHarnessDto {
            id: codex.clone(),
            display_name: String::from("Codex"),
            short_label: String::from("CDX"),
            vendor: Some(String::from("OpenAI")),
            package_name: String::from("codex"),
            accent_css_var: String::from("--done"),
            nonfree: true,
            allowed: true,
            commands: Vec::new(),
        },
        ManagerHarnessDto {
            id: pi.clone(),
            display_name: String::from("Pi"),
            short_label: String::from("PI"),
            vendor: None,
            package_name: String::from("pi-agent"),
            accent_css_var: String::from("--review"),
            nonfree: false,
            allowed: true,
            commands: Vec::new(),
        },
    ]
}

pub fn default_catalog() -> HarnessResult<ManagerCatalogResponse> {
    let agy = harness_id("agy")?;
    let cc = harness_id("cc")?;
    let codex = harness_id("codex")?;
    let pi = harness_id("pi")?;
    let harnesses = default_catalog_harnesses(&agy, &cc, &codex, &pi);
    Ok(ManagerCatalogResponse {
        harnesses,
        models: vec![
            ManagerModelDto {
                id: String::from("gemini-neon"),
                name: String::from("Gemini Neon"),
                harness: agy.clone(),
                provider: None,
                context: Some(String::from("1M")),
                default_effort: ReasoningEffortLevel::Medium,
                supported_efforts: vec![
                    ReasoningEffortLevel::Low,
                    ReasoningEffortLevel::Medium,
                    ReasoningEffortLevel::High,
                    ReasoningEffortLevel::XHigh,
                ],
            },
            ManagerModelDto {
                id: String::from("gemini-helium"),
                name: String::from("Gemini Helium"),
                harness: agy,
                provider: None,
                context: Some(String::from("1M")),
                default_effort: ReasoningEffortLevel::Medium,
                supported_efforts: vec![
                    ReasoningEffortLevel::Low,
                    ReasoningEffortLevel::Medium,
                    ReasoningEffortLevel::High,
                ],
            },
            ManagerModelDto {
                id: String::from("claude-opus-5-5"),
                name: String::from("Claude Opus 5.5"),
                harness: cc.clone(),
                provider: None,
                context: Some(String::from("200K")),
                default_effort: ReasoningEffortLevel::High,
                supported_efforts: vec![
                    ReasoningEffortLevel::Low,
                    ReasoningEffortLevel::Medium,
                    ReasoningEffortLevel::High,
                ],
            },
            ManagerModelDto {
                id: String::from("claude-sonnet-4-5"),
                name: String::from("Claude Sonnet 4.5"),
                harness: cc,
                provider: None,
                context: Some(String::from("200K")),
                default_effort: ReasoningEffortLevel::Medium,
                supported_efforts: vec![ReasoningEffortLevel::Low, ReasoningEffortLevel::Medium],
            },
            ManagerModelDto {
                id: String::from("gpt-5-codex"),
                name: String::from("GPT-5 Codex"),
                harness: codex,
                provider: None,
                context: Some(String::from("256K")),
                default_effort: ReasoningEffortLevel::Medium,
                supported_efforts: vec![ReasoningEffortLevel::Medium, ReasoningEffortLevel::High],
            },
            ManagerModelDto {
                id: String::from("pi-compact"),
                name: String::from("Pi Compact"),
                harness: pi,
                provider: None,
                context: Some(String::from("128K")),
                default_effort: ReasoningEffortLevel::Low,
                supported_efforts: vec![ReasoningEffortLevel::Low, ReasoningEffortLevel::Medium],
            },
        ],
        discovering_harnesses: Vec::new(),
        enforce_allowlist: false,
        disabled_models: Vec::new(),
    })
}

pub fn empty_board(project_id: &str) -> BoardSnapshot {
    BoardSnapshot {
        project_id: project_id.to_owned(),
        milestones: Vec::new(),
        unassigned: StatusBuckets::default(),
        task_relations: Vec::new(),
        milestone_dependencies: Vec::new(),
        task_snippets: Vec::new(),
        drafts: Vec::new(),
        comments: Vec::new(),
        evidence: Vec::new(),
        requests: Vec::new(),
        session_mutex: beamshift_contracts::ProjectSessionMutexDto::default(),
    }
}

pub fn clean_git_status() -> GitStatusResponse {
    GitStatusResponse {
        is_primary_worktree: true,
        repo: GitRepoStatus::Repo(GitRepoSnapshot {
            head: GitHeadState::Branch {
                name: String::from("main"),
                upstream: Some(String::from("origin/main")),
                ahead: 0,
                behind: 0,
            },
            has_remote: true,
            conflicts: Vec::new(),
            staged: Vec::new(),
            unstaged: Vec::new(),
            untracked: Vec::new(),
            total_additions: 0,
            total_deletions: 0,
        }),
    }
}

pub fn default_dashboard_snapshot() -> DashboardSnapshot {
    DashboardSnapshot {
        timestamp_ms: FIXED_CLOCK_START_MS,
        vitals: HostVitalsSnapshot {
            source: VitalsSourceWire::ProcFallback,
            system: HostSystemPill {
                uptime_seconds: 86_400,
                total_threads: 420,
                running_threads: 4,
                process_count: 185,
                last_pid: 42_000,
                oom_kill_count: 0,
                ksm_saved_bytes: 0,
            },
            cpu: HostCpuVitals {
                usage_percent: 18.5,
                freq_mhz: Some(3_400),
                temp_celsius: Some(52.0),
                pressure_avg10: 0.2,
                core_count: 16,
            },
            memory: HostMemoryVitals {
                used_bytes: 12 * 1024 * 1024 * 1024,
                total_bytes: 64 * 1024 * 1024 * 1024,
                percent: 18.75,
                pressure_avg10: 0.0,
                vms_rss_bytes: 4 * 1024 * 1024 * 1024,
                cache_bytes: 6 * 1024 * 1024 * 1024,
                ksm_saved_bytes: 0,
            },
            network: HostNetworkVitals {
                download_bytes_per_sec: 12_800,
                upload_bytes_per_sec: 4_200,
                latency_ms: Some(1.4),
                connected: true,
            },
            disk: HostDiskVitals {
                read_bytes_per_sec: 0,
                write_bytes_per_sec: 64_000,
                iops: 12,
                pressure_avg10: 0.0,
            },
            history_capacity: 60,
            history: Vec::new(),
        },
        attention: WorkspaceAttentionSummary {
            project_count: 1,
            worktree_count: 1,
            running_vms: 1,
            unresponsive_vms: 0,
            pressure_vms: 0,
            active_tabs: 0,
            active_agents: 2,
            board_in_review: 1,
            board_open_requests: 0,
            board_in_progress: 2,
            board_attention_project_id: Some(String::from(PROJECT_ID)),
            pending_host_approvals: 0,
        },
        vms: Vec::new(),
    }
}

pub fn default_roles() -> Vec<RoleSummaryDto> {
    let all_ids: Vec<i64> = (1..=26).collect();
    vec![RoleSummaryDto {
        id: 1,
        name: String::from("Owner"),
        immutable: true,
        explicit_grants: ExplicitGrantsDto {
            global_permission_ids: all_ids.clone(),
            project_permission_ids: BTreeMap::new(),
        },
        effective: EffectivePermissionsDto {
            global_permission_ids: all_ids,
            project_permission_ids: BTreeMap::new(),
        },
        active_link_count: 1,
        created_at: FIXED_CLOCK_START_MS - 86_400_000,
        updated_at: FIXED_CLOCK_START_MS - 86_400_000,
    }]
}

pub fn base_shell_fixtures(
    host_commands: &HostCommandSnapshotRecord,
    headless_sessions: &[HeadlessSessionSummary],
) -> HarnessResult<Vec<ResponseFixture>> {
    let me = full_access_me();
    let projects = default_projects();
    let consent = default_harness_consent()?;
    let tabs: Vec<TabSummary> = Vec::new();
    let vms = VmCatalogResponse {
        running: Vec::new(),
        entrypoints: Vec::new(),
        host_shell: Some(String::from("/bin/bash")),
    };
    let tls = HostTlsStatusDto {
        tls_enabled: false,
        tailscale_issue: None,
    };
    let voice = VoiceStatusResponse {
        model_installed: true,
    };

    Ok(vec![
        ResponseFixture::held_ws("shell.ws", "/ws"),
        ResponseFixture::get_json("shell.me", "/api/me", FixturePolicy::Repeat, &me)?,
        ResponseFixture::get_json(
            "shell.projects",
            "/api/projects",
            FixturePolicy::Repeat,
            &projects,
        )?,
        ResponseFixture::get_json(
            "shell.harnesses_consent",
            "/api/harnesses/consent",
            FixturePolicy::Repeat,
            &consent,
        )?,
        ResponseFixture::get_json(
            "shell.voice_status",
            "/api/voice/status",
            FixturePolicy::Repeat,
            &voice,
        )?,
        ResponseFixture::get_json(
            "shell.host_commands",
            "/api/host-commands",
            FixturePolicy::Repeat,
            host_commands,
        )?,
        ResponseFixture::get_json(
            "shell.host_tls",
            "/api/host/tls",
            FixturePolicy::Repeat,
            &tls,
        )?,
        ResponseFixture::get_json("shell.tabs", "/api/tabs", FixturePolicy::Repeat, &tabs)?,
        ResponseFixture::get_json("shell.vms", "/api/vms", FixturePolicy::Repeat, &vms)?
            .with_optional(),
        ResponseFixture::get_json(
            "shell.headless_sessions",
            "/api/sessions/headless",
            FixturePolicy::Repeat,
            &headless_sessions,
        )?
        .with_optional(),
    ])
}

pub fn project_stage_fixtures(project_id: &str) -> HarnessResult<Vec<ResponseFixture>> {
    let board = empty_board(project_id);
    let git = clean_git_status();
    let mutex = beamshift_contracts::ProjectSessionMutexDto::default();
    Ok(vec![
        ResponseFixture::get_json(
            "project.board",
            format!("/api/projects/{project_id}/board"),
            FixturePolicy::Repeat,
            &board,
        )?,
        ResponseFixture::get_json(
            "project.git_status",
            format!("/api/projects/{project_id}/git/status"),
            FixturePolicy::Repeat,
            &git,
        )?
        .with_optional(),
        ResponseFixture::get_json(
            "project.sessions_mutex",
            format!("/api/projects/{project_id}/sessions/mutex"),
            FixturePolicy::Repeat,
            &mutex,
        )?
        .with_optional(),
        ResponseFixture::get_json(
            "project.worktrees",
            format!("/api/projects/{project_id}/worktrees"),
            FixturePolicy::Repeat,
            &Vec::<beamshift_contracts::ProjectWorktreeRecord>::new(),
        )?
        .with_optional(),
    ])
}

pub fn settings_access_fixtures() -> HarnessResult<Vec<ResponseFixture>> {
    let roles = default_roles();
    let links: Vec<AccessLinkDto> = Vec::new();
    Ok(vec![
        ResponseFixture::get_json(
            "settings.roles",
            "/api/access/roles",
            FixturePolicy::Repeat,
            &roles,
        )?,
        ResponseFixture::get_json(
            "settings.links",
            "/api/access/links",
            FixturePolicy::Repeat,
            &links,
        )?,
    ])
}
