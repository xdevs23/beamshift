// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;
use std::time::Instant;

use beamshift_confined_fs::{ConfinedRoot, resolve_existing_path};
use beamshift_contracts::{
    ConversationKindWire, SubsystemStateWire, VmGuestProcess, VmHealthStatusWire,
    VmObservabilityRecord, VmSubsystemCheck, VmSubsystemKindWire,
};
use beamshift_core::ledger::{ConversationId, ConversationKind};
use beamshift_core::project::Project;
use beamshift_core::subagent::SubagentId;
use beamshift_core::terminal::{TabMeta, TabOwner};
use beamshift_core::worktree::ProjectWorktree;
use beamshift_guest_wire::VmTelemetryReport;
use beamshift_host_memory::{KIB_BYTES, parse_proc_kib_field};
use beamshift_isolated_vm::isolated_vm_registry_dir;
use beamshift_store::VmConversationMetadata;
use nix::fcntl::OFlag;
use nix::unistd::{SysconfVar, sysconf};
use tracing::{debug, warn};

use super::vitals::read_host_uptime_seconds;
use crate::fs_browse;
use crate::mcp_auth::McpTokenBroker;
use crate::routes::ServerContext;
use crate::vm_files::{TelemetryProbeOutcome, sanitize_untrusted_text};
use crate::vms::RunningVmRecord;

const SERIAL_TAIL_MAX_BYTES: u64 = 16 * 1024;
const MAX_DIAGNOSTIC_LINES: usize = 8;
const MAX_DIAGNOSTIC_LINE_CHARS: usize = 256;
const MEMORY_PRESSURE_AVAILABLE_PERCENT: u64 = 10;
const STORAGE_WARNING_USED_PERCENT: u64 = 85;
const MAX_PROCESS_TREE_PIDS: usize = 128;

const HUNG_PATTERNS: &[&str] = &[
    "blocked for more than",
    "soft lockup",
    "rcu_sched self-detected stall",
];
const OOM_PATTERNS: &[&str] = &["Out of memory: Killed process", "oom-killer"];

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct VmProcessKey {
    vm_id: String,
    pid: u32,
    start_ticks: u64,
}

struct PidCpuSample {
    pid: u32,
    start_ticks: u64,
    cpu_ticks: u64,
}

#[derive(Default)]
pub struct VmCpuTracker {
    samples: HashMap<VmProcessKey, (u64, Instant)>,
}

impl VmCpuTracker {
    fn sample_tree_cpu_percent(
        &mut self,
        vm_id: &str,
        samples: &[PidCpuSample],
        now: Instant,
    ) -> Option<f64> {
        let mut total_tenths: u32 = 0;
        let mut matched_any = false;
        for sample in samples {
            let key = VmProcessKey {
                vm_id: vm_id.to_owned(),
                pid: sample.pid,
                start_ticks: sample.start_ticks,
            };
            if let Some(tenths) = self.sample_pid_cpu_tenths(key, sample.cpu_ticks, now) {
                total_tenths = total_tenths.saturating_add(tenths);
                matched_any = true;
            }
        }
        matched_any.then(|| f64::from(total_tenths) / 10.0)
    }

    fn sample_pid_cpu_tenths(
        &mut self,
        key: VmProcessKey,
        cpu_ticks: u64,
        now: Instant,
    ) -> Option<u32> {
        let prev = self.samples.insert(key, (cpu_ticks, now));
        let (prev_ticks, prev_at) = prev?;
        let elapsed_ms = now.saturating_duration_since(prev_at).as_millis();
        if elapsed_ms == 0 {
            return None;
        }
        let clk_tck = u128::from(host_clk_tck()?);
        let delta_ticks = cpu_ticks.saturating_sub(prev_ticks);
        let denom = clk_tck.saturating_mul(elapsed_ms);
        if denom == 0 {
            return None;
        }
        let tenths = u128::from(delta_ticks).saturating_mul(1_000_000) / denom;
        Some(u32::try_from(tenths).unwrap_or(u32::MAX))
    }

    fn retain_keys(&mut self, live_keys: &HashSet<VmProcessKey>) {
        self.samples.retain(|key, _| live_keys.contains(key));
    }
}

struct RawProcStat {
    state_char: char,
    ppid: Option<u32>,
    cpu_ticks: u64,
    start_ticks: Option<u64>,
}

struct RawHostProc {
    rss_bytes: Option<u64>,
    pss_bytes: Option<u64>,
    shared_bytes: Option<u64>,
    state_char: Option<char>,
    cpu_samples: Vec<PidCpuSample>,
    uptime_seconds: Option<u64>,
}

impl RawHostProc {
    const fn empty() -> Self {
        Self {
            rss_bytes: None,
            pss_bytes: None,
            shared_bytes: None,
            state_char: None,
            cpu_samples: Vec::new(),
            uptime_seconds: None,
        }
    }
}

pub struct RawVmHostData {
    sampled_at: Instant,
    proc_info: RawHostProc,
    serial: SerialDiagnostics,
    handed_off: bool,
    voidport_alive: bool,
    canonical_project_path: Option<PathBuf>,
}

struct SerialDiagnostics {
    lines: Vec<String>,
}

impl SerialDiagnostics {
    const fn empty() -> Self {
        Self { lines: Vec::new() }
    }

    fn has_hung(&self) -> bool {
        self.lines
            .iter()
            .any(|line| HUNG_PATTERNS.iter().any(|pattern| line.contains(pattern)))
    }

    fn has_oom(&self) -> bool {
        self.lines
            .iter()
            .any(|line| OOM_PATTERNS.iter().any(|pattern| line.contains(pattern)))
    }

    fn mentions_voidport(&self) -> bool {
        self.lines
            .iter()
            .any(|line| line.contains("voidport") || line.contains("virtio_fs"))
    }

    fn mentions_guest_svc(&self) -> bool {
        self.lines
            .iter()
            .any(|line| line.contains("isolated-vm-gue"))
    }
}

#[derive(Default)]
struct GuestMemoryFields {
    anon_bytes: Option<u64>,
    cache_bytes: Option<u64>,
    tmpfs_bytes: Option<u64>,
    balloon_held_bytes: Option<u64>,
    mem_launched_bytes: Option<u64>,
    store_used_bytes: Option<u64>,
    store_total_bytes: Option<u64>,
    top_processes: Vec<VmGuestProcess>,
}

impl GuestMemoryFields {
    fn from_probe(probe: TelemetryProbeOutcome) -> Self {
        match probe {
            TelemetryProbeOutcome::Ok(report) => Self {
                anon_bytes: report.anon_bytes,
                cache_bytes: report.cache_bytes,
                tmpfs_bytes: report.tmpfs_bytes.or(report.shmem_bytes),
                balloon_held_bytes: report.balloon_held_bytes,
                mem_launched_bytes: report.mem_launched_bytes.or(report.mem_total_bytes),
                store_used_bytes: report.store_used_bytes,
                store_total_bytes: report.store_total_bytes,
                top_processes: report
                    .top_processes
                    .into_iter()
                    .map(|proc_item| VmGuestProcess {
                        pid: proc_item.pid,
                        name: proc_item.name,
                        resident_bytes: proc_item.resident_bytes,
                    })
                    .collect(),
            },
            TelemetryProbeOutcome::NotConnected
            | TelemetryProbeOutcome::Unsupported
            | TelemetryProbeOutcome::Timeout
            | TelemetryProbeOutcome::Failed => Self::default(),
        }
    }
}

struct TrustedVmRoots {
    registry_root: ConfinedRoot,
    runtime_root: ConfinedRoot,
}

fn resolve_trusted_vm_roots() -> Option<TrustedVmRoots> {
    let raw_registry = isolated_vm_registry_dir()?;
    let registry_root = ConfinedRoot::open(&raw_registry).ok()?;
    let runtime_root = registry_root
        .as_path()
        .parent()
        .filter(|parent| parent.file_name().and_then(|name| name.to_str()) == Some("isolated-vm"))
        .and_then(|parent| match ConfinedRoot::open(parent) {
            Ok(root) => Some(root),
            Err(err) => {
                debug!(
                    path = %parent.display(),
                    %err,
                    "failed to open isolated-vm runtime root; falling back to registry root"
                );
                None
            }
        })
        .unwrap_or_else(|| registry_root.clone());
    Some(TrustedVmRoots {
        registry_root,
        runtime_root,
    })
}

pub fn read_raw_vm_host_data(records: &[RunningVmRecord]) -> Vec<RawVmHostData> {
    let sampled_at = Instant::now();
    let host_uptime = read_host_uptime_seconds();
    let trusted_roots = resolve_trusted_vm_roots();

    records
        .iter()
        .map(|record| {
            let proc_info = record
                .pid
                .map_or_else(RawHostProc::empty, |pid| read_host_proc(pid, host_uptime));

            let confined_vm_dir = trusted_roots.as_ref().and_then(|roots| {
                record
                    .vm_dir
                    .as_deref()
                    .and_then(|dir| roots.registry_root.resolve_existing_absolute_dir(dir).ok())
            });

            let serial = confined_vm_dir
                .as_deref()
                .map_or_else(SerialDiagnostics::empty, |dir| {
                    read_serial_diagnostics(&dir.join("serial.log"))
                });

            let handed_off = confined_vm_dir.as_deref().is_some_and(|dir| {
                fs::symlink_metadata(dir.join("handed-off"))
                    .is_ok_and(|meta| meta.file_type().is_file())
            });

            let voidport_alive = trusted_roots.as_ref().is_some_and(|roots| {
                let control_ok = record
                    .voidport_control
                    .as_deref()
                    .is_some_and(|path| roots.runtime_root.resolve_existing_absolute(path).is_ok());
                let server_ok = record.file_server.as_deref().is_some_and(|path| {
                    roots
                        .runtime_root
                        .resolve_existing_absolute(Path::new(path))
                        .is_ok()
                });
                control_ok || server_ok
            });

            let canonical_project_path = record
                .project_path
                .as_deref()
                .and_then(|path| resolve_existing_path(Path::new(path)).ok());

            RawVmHostData {
                sampled_at,
                proc_info,
                serial,
                handed_off,
                voidport_alive,
                canonical_project_path,
            }
        })
        .collect()
}

pub fn sample_vm_telemetry(
    records: &[RunningVmRecord],
    context: &ServerContext,
) -> Vec<TelemetryProbeOutcome> {
    records
        .iter()
        .map(|record| {
            let Some(token) = context.clipboard.token_for_vm(&record.id) else {
                return TelemetryProbeOutcome::NotConnected;
            };
            context
                .vm_files
                .sample_vm_telemetry(&token, &context.shutdown)
        })
        .collect()
}

pub fn collect_vm_conversation_ids(
    records: &[RunningVmRecord],
    vm_conversations: &HashMap<String, i64>,
    workspaces_root: &Path,
) -> Vec<ConversationId> {
    let canonical_root = resolve_existing_path(workspaces_root).ok();
    let mut ids = Vec::new();
    let mut seen = HashSet::new();
    for record in records {
        if let Some(&raw_id) = vm_conversations.get(&record.id) {
            let conv_id = ConversationId::new(raw_id);
            if seen.insert(conv_id) {
                ids.push(conv_id);
            }
            continue;
        }
        if let Some(project_path) = record.project_path.as_deref() {
            let canonical_path = resolve_existing_path(Path::new(project_path)).ok();
            if let Some(conv_id) = parse_workspace_conversation_id(
                project_path,
                canonical_path.as_deref(),
                workspaces_root,
                canonical_root.as_deref(),
            ) && seen.insert(conv_id)
            {
                ids.push(conv_id);
            }
        }
    }
    ids
}

fn parse_workspace_conversation_id(
    actual_path: &str,
    canonical_actual: Option<&Path>,
    workspaces_root: &Path,
    canonical_workspaces_root: Option<&Path>,
) -> Option<ConversationId> {
    let trimmed = actual_path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let raw_path = Path::new(trimmed);
    let candidate = extract_direct_child_name(raw_path, workspaces_root)
        .or_else(|| {
            canonical_workspaces_root
                .and_then(|canon_root| extract_direct_child_name(raw_path, canon_root))
        })
        .or_else(|| {
            canonical_actual.and_then(|canon_path| {
                canonical_workspaces_root
                    .and_then(|canon_root| extract_direct_child_name(canon_path, canon_root))
                    .or_else(|| extract_direct_child_name(canon_path, workspaces_root))
            })
        })?;
    parse_conversation_dir_id(candidate)
}

fn extract_direct_child_name<'a>(path: &'a Path, parent: &Path) -> Option<&'a str> {
    let rel = path.strip_prefix(parent).ok()?;
    let mut components = rel.components();
    let Component::Normal(name) = components.next()? else {
        return None;
    };
    if components.next().is_some() {
        return None;
    }
    name.to_str()
}

fn parse_conversation_dir_id(name: &str) -> Option<ConversationId> {
    let raw = name.strip_prefix("conv-")?;
    let id: i64 = raw.parse().ok()?;
    (id > 0 && format!("conv-{id}") == name).then(|| ConversationId::new(id))
}

const fn conversation_kind_to_wire(kind: ConversationKind) -> ConversationKindWire {
    match kind {
        ConversationKind::Manager => ConversationKindWire::Manager,
        ConversationKind::Coding => ConversationKindWire::Coding,
        ConversationKind::Subagent => ConversationKindWire::Subagent,
        ConversationKind::Scratch => ConversationKindWire::Scratch,
    }
}

pub struct VmAssembleInputs<'a> {
    pub records: Vec<RunningVmRecord>,
    pub host_data: Vec<RawVmHostData>,
    pub probes: Vec<TelemetryProbeOutcome>,
    pub projects: &'a [Project],
    pub worktrees: &'a [ProjectWorktree],
    pub tabs: &'a [TabMeta],
    pub owned_vm_ids: &'a HashSet<String>,
    pub vm_conversations: &'a HashMap<String, i64>,
    pub conversation_metadata: &'a HashMap<ConversationId, VmConversationMetadata>,
    pub workspaces_root: &'a Path,
    pub mcp_auth: &'a McpTokenBroker,
}

pub fn assemble_vm_records(
    inputs: VmAssembleInputs<'_>,
    cpu_tracker: &mut VmCpuTracker,
) -> Vec<VmObservabilityRecord> {
    let live_keys: HashSet<VmProcessKey> = inputs
        .records
        .iter()
        .zip(&inputs.host_data)
        .flat_map(|(rec, raw)| {
            raw.proc_info.cpu_samples.iter().map(|sample| VmProcessKey {
                vm_id: rec.id.clone(),
                pid: sample.pid,
                start_ticks: sample.start_ticks,
            })
        })
        .collect();
    cpu_tracker.retain_keys(&live_keys);

    let project_by_id: HashMap<&str, &Project> = inputs
        .projects
        .iter()
        .map(|project| (project.id.as_str(), project))
        .collect();
    let canonical_workspaces_root = resolve_existing_path(inputs.workspaces_root).ok();

    let ctx = VmAssembleContext {
        projects: inputs.projects,
        worktrees: inputs.worktrees,
        project_by_id: &project_by_id,
        tabs: inputs.tabs,
        owned_vm_ids: inputs.owned_vm_ids,
        vm_conversations: inputs.vm_conversations,
        conversation_metadata: inputs.conversation_metadata,
        workspaces_root: inputs.workspaces_root,
        canonical_workspaces_root: canonical_workspaces_root.as_deref(),
        mcp_auth: inputs.mcp_auth,
    };

    inputs
        .records
        .into_iter()
        .zip(inputs.host_data)
        .zip(inputs.probes)
        .map(|((record, raw_host), probe)| {
            build_vm_record(record, raw_host, probe, &ctx, cpu_tracker)
        })
        .collect()
}

struct VmAssembleContext<'a> {
    projects: &'a [Project],
    worktrees: &'a [ProjectWorktree],
    project_by_id: &'a HashMap<&'a str, &'a Project>,
    tabs: &'a [TabMeta],
    owned_vm_ids: &'a HashSet<String>,
    vm_conversations: &'a HashMap<String, i64>,
    conversation_metadata: &'a HashMap<ConversationId, VmConversationMetadata>,
    workspaces_root: &'a Path,
    canonical_workspaces_root: Option<&'a Path>,
    mcp_auth: &'a McpTokenBroker,
}

struct WorkspaceIdentity {
    project_id: Option<String>,
    project_name: Option<String>,
    branch: Option<String>,
    scratch_name: Option<String>,
}

impl WorkspaceIdentity {
    const fn empty() -> Self {
        Self {
            project_id: None,
            project_name: None,
            branch: None,
            scratch_name: None,
        }
    }

    const fn scratch(name: Option<String>) -> Self {
        Self {
            project_id: None,
            project_name: None,
            branch: None,
            scratch_name: name,
        }
    }

    const fn project(
        project_id: String,
        project_name: Option<String>,
        branch: Option<String>,
    ) -> Self {
        Self {
            project_id: Some(project_id),
            project_name,
            branch,
            scratch_name: None,
        }
    }
}

fn resolve_vm_conversation<'a>(
    record: &RunningVmRecord,
    canonical_actual: Option<&Path>,
    ctx: &'a VmAssembleContext<'a>,
) -> (Option<i64>, Option<&'a VmConversationMetadata>) {
    if let Some(&raw_id) = ctx.vm_conversations.get(&record.id) {
        let conv_id = ConversationId::new(raw_id);
        return (Some(raw_id), ctx.conversation_metadata.get(&conv_id));
    }
    if let Some(actual_path) = record.project_path.as_deref()
        && let Some(conv_id) = parse_workspace_conversation_id(
            actual_path,
            canonical_actual,
            ctx.workspaces_root,
            ctx.canonical_workspaces_root,
        )
        && let Some(meta) = ctx.conversation_metadata.get(&conv_id)
    {
        return (Some(conv_id.as_i64()), Some(meta));
    }
    (None, None)
}

fn build_vm_record(
    record: RunningVmRecord,
    raw_host: RawVmHostData,
    probe: TelemetryProbeOutcome,
    ctx: &VmAssembleContext<'_>,
    cpu_tracker: &mut VmCpuTracker,
) -> VmObservabilityRecord {
    let host_cpu_percent = cpu_tracker.sample_tree_cpu_percent(
        &record.id,
        &raw_host.proc_info.cpu_samples,
        raw_host.sampled_at,
    );

    let matching_tab = ctx
        .tabs
        .iter()
        .find(|tab| tab.vm_id.as_deref() == Some(record.id.as_str()));

    let (conversation_id, conversation_meta) =
        resolve_vm_conversation(&record, raw_host.canonical_project_path.as_deref(), ctx);
    let is_headless = conversation_id.is_some()
        || crate::vms::is_headless_managed_record(
            &record,
            ctx.owned_vm_ids,
            ctx.workspaces_root,
            ctx.canonical_workspaces_root,
        );

    let identity = resolve_workspace_identity(
        &record,
        raw_host.canonical_project_path.as_deref(),
        matching_tab,
        conversation_meta,
        ctx,
    );

    let entrypoint = record
        .entrypoint
        .clone()
        .or_else(|| matching_tab.and_then(|tab| tab.entrypoint.clone()));
    let launcher_version = record
        .launcher
        .as_deref()
        .and_then(extract_launcher_version);
    let uptime_seconds = record.uptime_secs.or(raw_host.proc_info.uptime_seconds);
    let has_mcp = ctx.mcp_auth.has_vm_session(&record.id);

    let subsystems = build_subsystem_checks(
        &record,
        &raw_host,
        &probe,
        has_mcp,
        identity.scratch_name.is_some(),
    );

    let (health, health_summary) = classify_health(&record, &raw_host, &probe, &subsystems);
    let guest = GuestMemoryFields::from_probe(probe);

    let conversation_kind = conversation_meta.map(|meta| conversation_kind_to_wire(meta.kind));
    let parent_conversation_id =
        conversation_meta.and_then(|meta| meta.owner_conversation_id.map(ConversationId::as_i64));
    let parent_conversation_kind = conversation_meta
        .and_then(|meta| meta.owner_conversation_kind.map(conversation_kind_to_wire));
    let subagent_id = conversation_meta.and_then(|meta| meta.subagent_id.map(SubagentId::as_i64));

    VmObservabilityRecord {
        id: record.id,
        pid: record.pid,
        project_id: identity.project_id,
        project_name: identity.project_name,
        branch: identity.branch,
        scratch_name: identity.scratch_name,
        entrypoint,
        launcher_version,
        tab_id: matching_tab.map(|tab| tab.id.as_str().to_owned()),
        conversation_id,
        conversation_kind,
        parent_conversation_id,
        parent_conversation_kind,
        subagent_id,
        is_headless,
        uptime_seconds,
        health,
        health_summary,
        host_rss_bytes: raw_host.proc_info.rss_bytes,
        host_pss_bytes: raw_host.proc_info.pss_bytes,
        host_shared_bytes: raw_host.proc_info.shared_bytes,
        host_cpu_percent,
        guest_anon_bytes: guest.anon_bytes,
        guest_cache_bytes: guest.cache_bytes,
        guest_tmpfs_bytes: guest.tmpfs_bytes,
        guest_balloon_held_bytes: guest.balloon_held_bytes,
        guest_mem_launched_bytes: guest.mem_launched_bytes,
        store_used_bytes: guest.store_used_bytes,
        store_total_bytes: guest.store_total_bytes,
        top_processes: guest.top_processes,
        subsystems,
        diagnostic_lines: raw_host.serial.lines,
    }
}

fn resolve_workspace_identity(
    record: &RunningVmRecord,
    canonical_actual: Option<&Path>,
    matching_tab: Option<&TabMeta>,
    conversation_meta: Option<&VmConversationMetadata>,
    ctx: &VmAssembleContext<'_>,
) -> WorkspaceIdentity {
    if let Some(scratch) = &record.scratch {
        return WorkspaceIdentity::scratch(Some(scratch.name.clone()));
    }
    if let Some(actual_path) = record.project_path.as_deref()
        && let Some(identity) = resolve_path_identity(actual_path, canonical_actual, ctx)
    {
        return identity;
    }
    if let Some(tab) = matching_tab
        && let Some(identity) = resolve_tab_identity(tab, ctx)
    {
        return identity;
    }
    if let Some(meta) = conversation_meta
        && let Some(identity) = resolve_conversation_identity(meta, ctx)
    {
        return identity;
    }
    WorkspaceIdentity::empty()
}

fn resolve_path_identity(
    actual_path: &str,
    canonical_actual: Option<&Path>,
    ctx: &VmAssembleContext<'_>,
) -> Option<WorkspaceIdentity> {
    if let Some(worktree) = ctx
        .worktrees
        .iter()
        .find(|wt| fs_browse::paths_match(actual_path, canonical_actual, &wt.path))
    {
        let project_name = ctx
            .project_by_id
            .get(worktree.project_id.as_str())
            .map(|project| project.name.clone());
        return Some(WorkspaceIdentity::project(
            worktree.project_id.as_str().to_owned(),
            project_name,
            worktree.branch.clone(),
        ));
    }
    ctx.projects
        .iter()
        .find(|proj| fs_browse::paths_match(actual_path, canonical_actual, &proj.root_path))
        .map(|project| {
            WorkspaceIdentity::project(
                project.id.as_str().to_owned(),
                Some(project.name.clone()),
                None,
            )
        })
}

fn resolve_tab_identity(tab: &TabMeta, ctx: &VmAssembleContext<'_>) -> Option<WorkspaceIdentity> {
    match &tab.owner {
        TabOwner::Project(project_id) => {
            let project_name = ctx
                .project_by_id
                .get(project_id.as_str())
                .map(|project| project.name.clone());
            Some(WorkspaceIdentity::project(
                project_id.as_str().to_owned(),
                project_name,
                None,
            ))
        }
        TabOwner::Scratch(scratch) => Some(WorkspaceIdentity::scratch(Some(scratch.name.clone()))),
        TabOwner::HostLogin { .. } => None,
    }
}

fn resolve_conversation_identity(
    meta: &VmConversationMetadata,
    ctx: &VmAssembleContext<'_>,
) -> Option<WorkspaceIdentity> {
    if meta.kind == ConversationKind::Scratch {
        return Some(WorkspaceIdentity::scratch(meta.scratch_name.clone()));
    }
    let project_id = meta.project_id.as_ref()?;
    let project_name = ctx
        .project_by_id
        .get(project_id.as_str())
        .map(|project| project.name.clone());
    let branch = meta
        .worktree_id
        .as_ref()
        .or(meta.owner_worktree_id.as_ref())
        .and_then(|wt_id| {
            ctx.worktrees
                .iter()
                .find(|wt| wt.id == *wt_id)
                .and_then(|wt| wt.branch.clone())
        });
    Some(WorkspaceIdentity::project(
        project_id.as_str().to_owned(),
        project_name,
        branch,
    ))
}

fn build_subsystem_checks(
    record: &RunningVmRecord,
    raw_host: &RawVmHostData,
    probe: &TelemetryProbeOutcome,
    has_mcp: bool,
    is_scratch: bool,
) -> Vec<VmSubsystemCheck> {
    vec![
        check_hypervisor(record.pid, raw_host.proc_info.state_char),
        check_guest_svc(&raw_host.serial, probe, raw_host.handed_off),
        check_voidport(record, raw_host.voidport_alive, &raw_host.serial),
        check_vm_files(probe),
        check_mcp(has_mcp, is_scratch),
    ]
}

fn check_hypervisor(pid: Option<u32>, state_char: Option<char>) -> VmSubsystemCheck {
    match (pid, state_char) {
        (Some(pid), Some('D')) => VmSubsystemCheck {
            kind: VmSubsystemKindWire::Hypervisor,
            state: SubsystemStateWire::Failed,
            detail: format!("PID {pid} blocked in D-state"),
        },
        (Some(pid), Some('Z')) => VmSubsystemCheck {
            kind: VmSubsystemKindWire::Hypervisor,
            state: SubsystemStateWire::Failed,
            detail: format!("PID {pid} is a zombie"),
        },
        (Some(pid), Some('X' | 'x')) => VmSubsystemCheck {
            kind: VmSubsystemKindWire::Hypervisor,
            state: SubsystemStateWire::Failed,
            detail: format!("PID {pid} is dead"),
        },
        (Some(pid), Some('T' | 't')) => VmSubsystemCheck {
            kind: VmSubsystemKindWire::Hypervisor,
            state: SubsystemStateWire::Warn,
            detail: format!("PID {pid} is stopped"),
        },
        (Some(pid), Some('R' | 'S' | 'I')) => VmSubsystemCheck {
            kind: VmSubsystemKindWire::Hypervisor,
            state: SubsystemStateWire::Ok,
            detail: format!("PID {pid} running"),
        },
        (Some(pid), Some(other)) => VmSubsystemCheck {
            kind: VmSubsystemKindWire::Hypervisor,
            state: SubsystemStateWire::Warn,
            detail: format!("PID {pid} in state {other}"),
        },
        (Some(pid), None) => VmSubsystemCheck {
            kind: VmSubsystemKindWire::Hypervisor,
            state: SubsystemStateWire::Failed,
            detail: format!("PID {pid} not readable"),
        },
        (None, _) => VmSubsystemCheck {
            kind: VmSubsystemKindWire::Hypervisor,
            state: SubsystemStateWire::Unknown,
            detail: String::from("PID unavailable"),
        },
    }
}

fn check_guest_svc(
    serial: &SerialDiagnostics,
    probe: &TelemetryProbeOutcome,
    handed_off: bool,
) -> VmSubsystemCheck {
    let has_guest_resources = matches!(
        probe,
        TelemetryProbeOutcome::Ok(report)
            if report.mem_launched_bytes.is_some() || report.store_total_bytes.is_some()
    );
    if serial.mentions_guest_svc() {
        VmSubsystemCheck {
            kind: VmSubsystemKindWire::GuestService,
            state: SubsystemStateWire::Failed,
            detail: String::from("Guest service lockup or OOM in serial.log"),
        }
    } else if has_guest_resources {
        VmSubsystemCheck {
            kind: VmSubsystemKindWire::GuestService,
            state: SubsystemStateWire::Ok,
            detail: String::from("Telemetry active"),
        }
    } else if handed_off {
        VmSubsystemCheck {
            kind: VmSubsystemKindWire::GuestService,
            state: SubsystemStateWire::Ok,
            detail: String::from("Handed off"),
        }
    } else {
        VmSubsystemCheck {
            kind: VmSubsystemKindWire::GuestService,
            state: SubsystemStateWire::Unknown,
            detail: String::from("Booting or not handed off"),
        }
    }
}

fn check_voidport(
    record: &RunningVmRecord,
    voidport_alive: bool,
    serial: &SerialDiagnostics,
) -> VmSubsystemCheck {
    if serial.mentions_voidport() {
        VmSubsystemCheck {
            kind: VmSubsystemKindWire::Voidport,
            state: SubsystemStateWire::Failed,
            detail: String::from("Hung task in serial.log"),
        }
    } else if voidport_alive {
        let detail = record.voidport_namespace.as_deref().map_or_else(
            || String::from("File server active"),
            |ns| format!("Namespace {}", short_prefix(ns, 8)),
        );
        VmSubsystemCheck {
            kind: VmSubsystemKindWire::Voidport,
            state: SubsystemStateWire::Ok,
            detail,
        }
    } else {
        VmSubsystemCheck {
            kind: VmSubsystemKindWire::Voidport,
            state: SubsystemStateWire::Unknown,
            detail: String::from("Not configured"),
        }
    }
}

fn check_vm_files(probe: &TelemetryProbeOutcome) -> VmSubsystemCheck {
    match probe {
        TelemetryProbeOutcome::Ok(_) => VmSubsystemCheck {
            kind: VmSubsystemKindWire::VmFiles,
            state: SubsystemStateWire::Ok,
            detail: String::from("Connected"),
        },
        TelemetryProbeOutcome::Unsupported => VmSubsystemCheck {
            kind: VmSubsystemKindWire::VmFiles,
            state: SubsystemStateWire::Ok,
            detail: String::from("Connected (legacy shim)"),
        },
        TelemetryProbeOutcome::Timeout => VmSubsystemCheck {
            kind: VmSubsystemKindWire::VmFiles,
            state: SubsystemStateWire::Failed,
            detail: String::from("Probe timed out"),
        },
        TelemetryProbeOutcome::Failed => VmSubsystemCheck {
            kind: VmSubsystemKindWire::VmFiles,
            state: SubsystemStateWire::Failed,
            detail: String::from("Probe failed"),
        },
        TelemetryProbeOutcome::NotConnected => VmSubsystemCheck {
            kind: VmSubsystemKindWire::VmFiles,
            state: SubsystemStateWire::Unknown,
            detail: String::from("Not connected"),
        },
    }
}

fn check_mcp(has_mcp: bool, is_scratch: bool) -> VmSubsystemCheck {
    if has_mcp {
        VmSubsystemCheck {
            kind: VmSubsystemKindWire::Mcp,
            state: SubsystemStateWire::Ok,
            detail: String::from("Board connected"),
        }
    } else if is_scratch {
        VmSubsystemCheck {
            kind: VmSubsystemKindWire::Mcp,
            state: SubsystemStateWire::Unknown,
            detail: String::from("Not attached (scratch)"),
        }
    } else {
        VmSubsystemCheck {
            kind: VmSubsystemKindWire::Mcp,
            state: SubsystemStateWire::Unknown,
            detail: String::from("Not attached"),
        }
    }
}

fn classify_hypervisor_failure(state_char: Option<char>) -> Option<(VmHealthStatusWire, String)> {
    let summary = match state_char {
        Some('D') => "Hypervisor process blocked in D-state",
        Some('Z') => "Hypervisor process is a zombie",
        Some('X' | 'x') => "Hypervisor process is dead",
        Some('T' | 't') => "Hypervisor process is stopped",
        None => "Hypervisor process state unavailable",
        Some(_) => return None,
    };
    Some((VmHealthStatusWire::Unresponsive, String::from(summary)))
}

fn classify_health(
    record: &RunningVmRecord,
    raw_host: &RawVmHostData,
    probe: &TelemetryProbeOutcome,
    subsystems: &[VmSubsystemCheck],
) -> (VmHealthStatusWire, String) {
    if record.pid.is_some()
        && let Some(failure) = classify_hypervisor_failure(raw_host.proc_info.state_char)
    {
        return failure;
    }

    if raw_host.serial.has_hung() {
        return (
            VmHealthStatusWire::Unresponsive,
            String::from("Kernel lockup or stall in serial.log"),
        );
    }

    match probe {
        TelemetryProbeOutcome::Timeout => {
            return (
                VmHealthStatusWire::Unresponsive,
                String::from("Guest telemetry probe timed out"),
            );
        }
        TelemetryProbeOutcome::Failed => {
            return (
                VmHealthStatusWire::Unresponsive,
                String::from("Guest telemetry probe failed"),
            );
        }
        TelemetryProbeOutcome::NotConnected | TelemetryProbeOutcome::Unsupported => {}
        TelemetryProbeOutcome::Ok(report) => {
            if raw_host.serial.has_oom() || is_guest_under_memory_pressure(report) {
                return (
                    VmHealthStatusWire::MemoryPressure,
                    String::from("Guest memory pressure"),
                );
            }
            if is_store_nearly_full(report) {
                return (
                    VmHealthStatusWire::StorageWarning,
                    String::from("/nix/.rw-store above 85%"),
                );
            }
        }
    }

    if raw_host.serial.has_oom() {
        return (
            VmHealthStatusWire::MemoryPressure,
            String::from("OOM event in serial.log"),
        );
    }

    if record.pid.is_none() {
        return (
            VmHealthStatusWire::Unknown,
            String::from("Hypervisor PID unavailable"),
        );
    }

    if matches!(probe, TelemetryProbeOutcome::NotConnected) {
        let summary = if raw_host.handed_off {
            String::from("Guest telemetry not connected")
        } else {
            String::from("Booting; guest telemetry not connected")
        };
        return (VmHealthStatusWire::Unknown, summary);
    }

    if subsystems
        .iter()
        .all(|check| check.state == SubsystemStateWire::Ok)
    {
        (
            VmHealthStatusWire::Healthy,
            String::from("All subsystems healthy"),
        )
    } else {
        (
            VmHealthStatusWire::Healthy,
            String::from("Core subsystems healthy"),
        )
    }
}

fn is_guest_under_memory_pressure(report: &VmTelemetryReport) -> bool {
    let available = report.vm_available_bytes.or(report.mem_available_bytes);
    let total = report.mem_launched_bytes.or(report.mem_total_bytes);
    if let (Some(avail), Some(total)) = (available, total)
        && total > 0
        && avail.saturating_mul(100) < total.saturating_mul(MEMORY_PRESSURE_AVAILABLE_PERCENT)
    {
        return true;
    }
    if let (Some(avail), Some(tmpfs), Some(balloon)) = (
        available,
        report.tmpfs_bytes.or(report.shmem_bytes),
        report.balloon_held_bytes,
    ) && balloon > 0
        && avail > 0
        && tmpfs.saturating_mul(2) > avail
    {
        return true;
    }
    false
}

fn is_store_nearly_full(report: &VmTelemetryReport) -> bool {
    let (Some(used), Some(total)) = (report.store_used_bytes, report.store_total_bytes) else {
        return false;
    };
    total > 0 && used.saturating_mul(100) > total.saturating_mul(STORAGE_WARNING_USED_PERCENT)
}

struct SingleProcSample {
    rss_bytes: Option<u64>,
    pss_bytes: Option<u64>,
    shared_bytes: Option<u64>,
    state_char: Option<char>,
    cpu_ticks: Option<u64>,
    start_ticks: Option<u64>,
}

fn read_single_proc(pid: u32) -> SingleProcSample {
    let proc_dir = Path::new("/proc").join(pid.to_string());
    let (rss_bytes, status_state) = read_proc_status(&proc_dir.join("status"));
    let (pss_bytes, shared_bytes) = read_proc_smaps_rollup(&proc_dir.join("smaps_rollup"));
    let stat = read_proc_stat(&proc_dir.join("stat"));
    let state_char = stat.as_ref().map(|entry| entry.state_char).or(status_state);
    let cpu_ticks = stat.as_ref().map(|entry| entry.cpu_ticks);
    let start_ticks = stat.as_ref().and_then(|entry| entry.start_ticks);
    SingleProcSample {
        rss_bytes,
        pss_bytes,
        shared_bytes,
        state_char,
        cpu_ticks,
        start_ticks,
    }
}

fn read_proc_ppid(pid: u32) -> Option<u32> {
    let stat_path = Path::new("/proc").join(pid.to_string()).join("stat");
    read_proc_stat(&stat_path)?.ppid
}

fn collect_process_tree_pids(root_pid: u32) -> Vec<u32> {
    let mut result = Vec::new();
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    if visited.insert(root_pid) {
        queue.push_back(root_pid);
    }
    while let Some(pid) = queue.pop_front() {
        result.push(pid);
        if result.len() >= MAX_PROCESS_TREE_PIDS {
            break;
        }
        let task_dir = Path::new("/proc").join(pid.to_string()).join("task");
        let Ok(tasks) = fs::read_dir(&task_dir) else {
            continue;
        };
        let mut child_pids = Vec::new();
        for task_entry in tasks.flatten() {
            let Ok(raw_children) = fs::read_to_string(task_entry.path().join("children")) else {
                continue;
            };
            for token in raw_children.split_whitespace() {
                if let Ok(child_pid) = token.parse::<u32>() {
                    child_pids.push(child_pid);
                }
            }
        }
        child_pids.sort_unstable();
        child_pids.dedup();
        for child_pid in child_pids {
            if visited.len() >= MAX_PROCESS_TREE_PIDS {
                break;
            }
            if visited.contains(&child_pid) {
                continue;
            }
            if read_proc_ppid(child_pid) != Some(pid) {
                continue;
            }
            if visited.insert(child_pid) {
                queue.push_back(child_pid);
            }
        }
    }
    result
}

const fn sum_optional_bytes(acc: &mut Option<u64>, value: Option<u64>) {
    if let Some(val) = value {
        *acc = Some(match *acc {
            Some(existing) => existing.saturating_add(val),
            None => val,
        });
    }
}

fn read_host_proc(root_pid: u32, host_uptime: u64) -> RawHostProc {
    let root = read_single_proc(root_pid);
    let mut primary_rss_bytes = root.rss_bytes;
    let mut primary_shared_bytes = root.shared_bytes;
    let mut pss_bytes = root.pss_bytes;
    let state_char = root.state_char;
    let mut cpu_samples = Vec::new();
    if let (Some(start_ticks), Some(cpu_ticks)) = (root.start_ticks, root.cpu_ticks) {
        cpu_samples.push(PidCpuSample {
            pid: root_pid,
            start_ticks,
            cpu_ticks,
        });
    }
    let uptime_seconds = match (root.start_ticks, host_clk_tck()) {
        (Some(ticks), Some(clk_tck)) => Some(host_uptime.saturating_sub(ticks / clk_tck)),
        _ => None,
    };

    for child_pid in collect_process_tree_pids(root_pid).into_iter().skip(1) {
        let child = read_single_proc(child_pid);
        sum_optional_bytes(&mut pss_bytes, child.pss_bytes);
        if let Some(child_rss) = child.rss_bytes
            && primary_rss_bytes.is_none_or(|best_rss| child_rss > best_rss)
        {
            primary_rss_bytes = Some(child_rss);
            primary_shared_bytes = child.shared_bytes;
        }
        if let (Some(start_ticks), Some(cpu_ticks)) = (child.start_ticks, child.cpu_ticks) {
            cpu_samples.push(PidCpuSample {
                pid: child_pid,
                start_ticks,
                cpu_ticks,
            });
        }
    }

    RawHostProc {
        rss_bytes: primary_rss_bytes,
        pss_bytes,
        shared_bytes: primary_shared_bytes,
        state_char,
        cpu_samples,
        uptime_seconds,
    }
}

fn read_proc_status(path: &Path) -> (Option<u64>, Option<char>) {
    let Ok(raw) = fs::read_to_string(path) else {
        return (None, None);
    };
    let rss_bytes = parse_proc_kib_field(&raw, "VmRSS").map(|kib| kib.saturating_mul(KIB_BYTES));
    let state_char = raw.lines().find_map(|line| {
        let value = line.strip_prefix("State:")?.trim();
        value.chars().next()
    });
    (rss_bytes, state_char)
}

fn read_proc_smaps_rollup(path: &Path) -> (Option<u64>, Option<u64>) {
    let Ok(raw) = fs::read_to_string(path) else {
        return (None, None);
    };
    let pss_bytes = parse_proc_kib_field(&raw, "Pss").map(|kib| kib.saturating_mul(KIB_BYTES));
    let shared_clean = parse_proc_kib_field(&raw, "Shared_Clean");
    let shared_dirty = parse_proc_kib_field(&raw, "Shared_Dirty");
    let shared_bytes = if shared_clean.is_some() || shared_dirty.is_some() {
        Some(
            shared_clean
                .unwrap_or(0)
                .saturating_add(shared_dirty.unwrap_or(0))
                .saturating_mul(KIB_BYTES),
        )
    } else {
        None
    };
    (pss_bytes, shared_bytes)
}

fn read_proc_stat(path: &Path) -> Option<RawProcStat> {
    let raw = fs::read_to_string(path).ok()?;
    let (_, after_comm) = raw.rsplit_once(')')?;
    let fields: Vec<&str> = after_comm.split_whitespace().collect();
    let state_char = fields.first()?.chars().next()?;
    let ppid = fields.get(1).and_then(|val| val.parse::<u32>().ok());
    let utime = fields.get(11)?.parse::<u64>().ok()?;
    let stime = fields.get(12)?.parse::<u64>().ok()?;
    let start_ticks = fields.get(19).and_then(|val| val.parse::<u64>().ok());
    Some(RawProcStat {
        state_char,
        ppid,
        cpu_ticks: utime.saturating_add(stime),
        start_ticks,
    })
}

fn host_clk_tck() -> Option<u64> {
    static CLK_TCK: OnceLock<Option<u64>> = OnceLock::new();
    *CLK_TCK.get_or_init(|| match sysconf(SysconfVar::CLK_TCK) {
        Ok(Some(val)) => match u64::try_from(val) {
            Ok(ticks) if ticks > 0 => Some(ticks),
            _ => {
                warn!(val, "sysconf(CLK_TCK) returned a non-positive value");
                None
            }
        },
        Ok(None) => {
            warn!("sysconf(CLK_TCK) returned no value");
            None
        }
        Err(err) => {
            warn!(%err, "sysconf(CLK_TCK) failed");
            None
        }
    })
}

fn read_serial_diagnostics(path: &Path) -> SerialDiagnostics {
    let flags = (OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_NOCTTY).bits();
    let Ok(mut file) = OpenOptions::new().read(true).custom_flags(flags).open(path) else {
        return SerialDiagnostics::empty();
    };
    let Ok(meta) = file.metadata() else {
        return SerialDiagnostics::empty();
    };
    if !meta.is_file() {
        return SerialDiagnostics::empty();
    }
    let file_len = meta.len();
    if file_len > SERIAL_TAIL_MAX_BYTES {
        let start = file_len.saturating_sub(SERIAL_TAIL_MAX_BYTES);
        if file.seek(SeekFrom::Start(start)).is_err() {
            return SerialDiagnostics::empty();
        }
    }
    let mut bytes = Vec::new();
    let mut limited = file.take(SERIAL_TAIL_MAX_BYTES);
    if limited.read_to_end(&mut bytes).is_err() {
        return SerialDiagnostics::empty();
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut lines = Vec::new();
    for raw_line in text.lines() {
        let cleaned = sanitize_untrusted_text(raw_line, MAX_DIAGNOSTIC_LINE_CHARS);
        if cleaned.is_empty() {
            continue;
        }
        let is_hung = HUNG_PATTERNS
            .iter()
            .any(|pattern| cleaned.contains(pattern));
        let is_oom = OOM_PATTERNS.iter().any(|pattern| cleaned.contains(pattern));
        if is_hung || is_oom {
            lines.push(cleaned);
        }
    }
    if lines.len() > MAX_DIAGNOSTIC_LINES {
        let keep_from = lines.len() - MAX_DIAGNOSTIC_LINES;
        lines = lines.split_off(keep_from);
    }
    SerialDiagnostics { lines }
}

fn extract_launcher_version(launcher: &str) -> Option<String> {
    let trimmed = launcher.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(after_store) = trimmed.strip_prefix("/nix/store/") {
        let store_entry = after_store.split('/').next()?;
        if let Some((hash, name)) = store_entry.split_once('-')
            && !hash.is_empty()
            && !name.is_empty()
        {
            return Some(format!("{name} @ {}", short_prefix(hash, 8)));
        }
        return Some(short_prefix(store_entry, 24).to_owned());
    }
    Path::new(trimmed)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

fn short_prefix(value: &str, max_chars: usize) -> &str {
    match value.char_indices().nth(max_chars) {
        Some((idx, _)) => &value[..idx],
        None => value,
    }
}

#[cfg(test)]
#[path = "vm_obs_tests.rs"]
mod tests;
