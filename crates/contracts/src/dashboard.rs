// SPDX-License-Identifier: AGPL-3.0-only

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VitalsSourceWire {
    ModernUxd,
    ProcFallback,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostSystemPill {
    pub uptime_seconds: u64,
    pub total_threads: u64,
    pub running_threads: u64,
    pub process_count: u64,
    pub last_pid: u64,
    pub oom_kill_count: u64,
    pub ksm_saved_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct HostCpuVitals {
    pub usage_percent: f64,
    pub freq_mhz: Option<u64>,
    pub temp_celsius: Option<f64>,
    pub pressure_avg10: f64,
    pub core_count: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct HostMemoryVitals {
    pub used_bytes: u64,
    pub total_bytes: u64,
    pub percent: f64,
    pub pressure_avg10: f64,
    pub vms_rss_bytes: u64,
    pub cache_bytes: u64,
    pub ksm_saved_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct HostNetworkVitals {
    pub download_bytes_per_sec: u64,
    pub upload_bytes_per_sec: u64,
    pub latency_ms: Option<f64>,
    pub connected: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct HostDiskVitals {
    pub read_bytes_per_sec: u64,
    pub write_bytes_per_sec: u64,
    pub iops: u64,
    pub pressure_avg10: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct VitalsHistoryPoint {
    pub timestamp_ms: i64,
    pub cpu_percent: f64,
    pub cpu_temp_celsius: Option<f64>,
    pub memory_percent: f64,
    pub memory_used_bytes: u64,
    pub net_rx_bps: u64,
    pub net_tx_bps: u64,
    pub disk_read_bps: u64,
    pub disk_write_bps: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostVitalsSnapshot {
    pub source: VitalsSourceWire,
    pub system: HostSystemPill,
    pub cpu: HostCpuVitals,
    pub memory: HostMemoryVitals,
    pub network: HostNetworkVitals,
    pub disk: HostDiskVitals,
    pub history_capacity: u32,
    pub history: Vec<VitalsHistoryPoint>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceAttentionSummary {
    pub project_count: usize,
    pub worktree_count: usize,
    pub running_vms: usize,
    pub unresponsive_vms: usize,
    pub pressure_vms: usize,
    pub active_tabs: usize,
    pub active_agents: usize,
    pub board_in_review: usize,
    pub board_open_requests: usize,
    pub board_in_progress: usize,
    pub board_attention_project_id: Option<String>,
    pub pending_host_approvals: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VmHealthStatusWire {
    Healthy,
    MemoryPressure,
    StorageWarning,
    Unresponsive,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubsystemStateWire {
    Ok,
    Warn,
    Failed,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VmSubsystemKindWire {
    Hypervisor,
    GuestService,
    Voidport,
    VmFiles,
    Mcp,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmSubsystemCheck {
    pub kind: VmSubsystemKindWire,
    pub state: SubsystemStateWire,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmGuestProcess {
    pub pid: u32,
    pub name: String,
    pub resident_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConversationKindWire {
    Manager,
    Coding,
    Subagent,
    Scratch,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VmObservabilityRecord {
    pub id: String,
    pub pid: Option<u32>,
    pub project_id: Option<String>,
    pub project_name: Option<String>,
    pub branch: Option<String>,
    pub scratch_name: Option<String>,
    pub entrypoint: Option<String>,
    pub launcher_version: Option<String>,
    pub tab_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_kind: Option<ConversationKindWire>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_conversation_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_conversation_kind: Option<ConversationKindWire>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_id: Option<i64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_headless: bool,
    pub uptime_seconds: Option<u64>,
    pub health: VmHealthStatusWire,
    pub health_summary: String,
    pub host_rss_bytes: Option<u64>,
    pub host_pss_bytes: Option<u64>,
    pub host_shared_bytes: Option<u64>,
    pub host_cpu_percent: Option<f64>,
    pub guest_anon_bytes: Option<u64>,
    pub guest_cache_bytes: Option<u64>,
    pub guest_tmpfs_bytes: Option<u64>,
    pub guest_balloon_held_bytes: Option<u64>,
    pub guest_mem_launched_bytes: Option<u64>,
    pub store_used_bytes: Option<u64>,
    pub store_total_bytes: Option<u64>,
    pub top_processes: Vec<VmGuestProcess>,
    pub subsystems: Vec<VmSubsystemCheck>,
    pub diagnostic_lines: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DashboardSnapshot {
    pub timestamp_ms: i64,
    pub vitals: HostVitalsSnapshot,
    pub attention: WorkspaceAttentionSummary,
    pub vms: Vec<VmObservabilityRecord>,
}

#[cfg(test)]
mod tests {
    use super::{ConversationKindWire, VmHealthStatusWire, VmObservabilityRecord};

    #[test]
    fn conversation_kind_wire_round_trips_and_decodes_unknown() -> Result<(), serde_json::Error> {
        for (variant, expected) in [
            (ConversationKindWire::Manager, r#""manager""#),
            (ConversationKindWire::Coding, r#""coding""#),
            (ConversationKindWire::Subagent, r#""subagent""#),
            (ConversationKindWire::Scratch, r#""scratch""#),
        ] {
            assert_eq!(serde_json::to_string(&variant)?, expected);
            assert_eq!(
                serde_json::from_str::<ConversationKindWire>(expected)?,
                variant
            );
        }
        assert_eq!(
            serde_json::from_str::<ConversationKindWire>(r#""future_role""#)?,
            ConversationKindWire::Unknown
        );
        Ok(())
    }

    #[test]
    fn vm_observability_record_is_headless_defaults_false_and_round_trips()
    -> Result<(), serde_json::Error> {
        let mut record = VmObservabilityRecord {
            id: String::from("vm-test"),
            pid: Some(123),
            project_id: Some(String::from("proj-1")),
            project_name: Some(String::from("Proj")),
            branch: None,
            scratch_name: None,
            entrypoint: None,
            launcher_version: None,
            tab_id: None,
            conversation_id: None,
            conversation_kind: None,
            parent_conversation_id: None,
            parent_conversation_kind: None,
            subagent_id: None,
            is_headless: false,
            uptime_seconds: Some(5),
            health: VmHealthStatusWire::Healthy,
            health_summary: String::from("Healthy"),
            host_rss_bytes: None,
            host_pss_bytes: None,
            host_shared_bytes: None,
            host_cpu_percent: None,
            guest_anon_bytes: None,
            guest_cache_bytes: None,
            guest_tmpfs_bytes: None,
            guest_balloon_held_bytes: None,
            guest_mem_launched_bytes: None,
            store_used_bytes: None,
            store_total_bytes: None,
            top_processes: Vec::new(),
            subsystems: Vec::new(),
            diagnostic_lines: Vec::new(),
        };
        let encoded_false = serde_json::to_string(&record)?;
        assert!(!encoded_false.contains("is_headless"));
        let decoded_false: VmObservabilityRecord = serde_json::from_str(&encoded_false)?;
        assert!(!decoded_false.is_headless);

        record.is_headless = true;
        let encoded_true = serde_json::to_string(&record)?;
        assert!(encoded_true.contains(r#""is_headless":true"#));
        let decoded_true: VmObservabilityRecord = serde_json::from_str(&encoded_true)?;
        assert!(decoded_true.is_headless);
        Ok(())
    }
}
