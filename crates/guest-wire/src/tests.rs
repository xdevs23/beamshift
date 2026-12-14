// SPDX-License-Identifier: AGPL-3.0-only

use crate::{
    BridgeErrorBody, ClipboardBridgeConfig, McpBridgeConfig, UnknownVmFileStreamStatus,
    UnknownVmFileWriteStatus, VmFilePollCommand, VmFileStatEntry, VmFileStreamStatus,
    VmFileWriteStatus, VmTelemetryProcess, VmTelemetryReport,
};

#[test]
fn clipboard_and_mcp_configs_roundtrip_and_redact_debug() -> Result<(), serde_json::Error> {
    let clipboard = ClipboardBridgeConfig {
        url: String::from("http://host.internal:4242/api/clipboard"),
        token: String::from("secret-clipboard-token"),
    };
    let clipboard_json = serde_json::to_string(&clipboard)?;
    let clipboard_decoded: ClipboardBridgeConfig = serde_json::from_str(&clipboard_json)?;
    assert_eq!(clipboard_decoded, clipboard);
    let clipboard_debug = format!("{clipboard:?}");
    assert!(!clipboard_debug.contains("secret-clipboard-token"));
    assert!(clipboard_debug.contains("<redacted>"));

    let mcp = McpBridgeConfig {
        url: String::from("http://host.internal:4242/api/mcp"),
        token: String::from("secret-mcp-jwt"),
    };
    let mcp_json = serde_json::to_string(&mcp)?;
    let mcp_decoded: McpBridgeConfig = serde_json::from_str(&mcp_json)?;
    assert_eq!(mcp_decoded, mcp);
    let mcp_debug = format!("{mcp:?}");
    assert!(!mcp_debug.contains("secret-mcp-jwt"));
    assert!(mcp_debug.contains("<redacted>"));
    Ok(())
}

#[test]
fn bridge_error_body_roundtrip() -> Result<(), serde_json::Error> {
    let body = BridgeErrorBody {
        message: String::from("No browser connected"),
    };
    let json = serde_json::to_string(&body)?;
    let decoded: BridgeErrorBody = serde_json::from_str(&json)?;
    assert_eq!(decoded, body);
    Ok(())
}

#[test]
fn poll_commands_roundtrip_with_exact_action_tag_and_omitted_defaults()
-> Result<(), serde_json::Error> {
    let minimal_read = VmFilePollCommand::Read {
        request_id: String::from("req-1"),
        path: String::from("/workspace/readme.md"),
        max_bytes: None,
        head_only: false,
        range: None,
        if_range_etag: None,
        if_none_match: None,
    };
    let minimal_json = serde_json::to_string(&minimal_read)?;
    assert_eq!(
        minimal_json,
        r#"{"action":"read","request_id":"req-1","path":"/workspace/readme.md"}"#
    );
    assert_eq!(
        serde_json::from_str::<VmFilePollCommand>(&minimal_json)?,
        minimal_read
    );

    let full_read = VmFilePollCommand::Read {
        request_id: String::from("req-2"),
        path: String::from("/workspace/video.mp4"),
        max_bytes: Some(String::from("16777216")),
        head_only: true,
        range: Some(String::from("0-1023")),
        if_range_etag: Some(String::from("\"abc\"")),
        if_none_match: Some(String::from("\"def\"")),
    };
    let full_json = serde_json::to_string(&full_read)?;
    assert_eq!(
        serde_json::from_str::<VmFilePollCommand>(&full_json)?,
        full_read
    );

    let write_cmd = VmFilePollCommand::Write {
        request_id: String::from("req-3"),
        filename: String::from("notes.txt"),
    };
    let write_json = serde_json::to_string(&write_cmd)?;
    assert_eq!(
        write_json,
        r#"{"action":"write","request_id":"req-3","filename":"notes.txt"}"#
    );
    assert_eq!(
        serde_json::from_str::<VmFilePollCommand>(&write_json)?,
        write_cmd
    );

    let stat_cmd = VmFilePollCommand::Stat {
        request_id: String::from("req-4"),
        cwd: Some(String::from("/workspace")),
        paths: vec![String::from("src/lib.rs"), String::from("~/notes.md")],
    };
    let stat_json = serde_json::to_string(&stat_cmd)?;
    assert_eq!(
        serde_json::from_str::<VmFilePollCommand>(&stat_json)?,
        stat_cmd
    );

    let stat_no_cwd = VmFilePollCommand::Stat {
        request_id: String::from("req-5"),
        cwd: None,
        paths: vec![String::from("/etc/hosts")],
    };
    let stat_no_cwd_json = serde_json::to_string(&stat_no_cwd)?;
    assert!(!stat_no_cwd_json.contains("cwd"));
    assert_eq!(
        serde_json::from_str::<VmFilePollCommand>(&stat_no_cwd_json)?,
        stat_no_cwd
    );

    let telemetry_cmd = VmFilePollCommand::Telemetry {
        request_id: String::from("req-6"),
    };
    let telemetry_json = serde_json::to_string(&telemetry_cmd)?;
    assert_eq!(
        telemetry_json,
        r#"{"action":"telemetry","request_id":"req-6"}"#
    );
    assert_eq!(
        serde_json::from_str::<VmFilePollCommand>(&telemetry_json)?,
        telemetry_cmd
    );
    Ok(())
}

#[test]
fn stat_entries_roundtrip() -> Result<(), serde_json::Error> {
    let entries = vec![
        VmFileStatEntry {
            raw: String::from("~/notes.txt"),
            resolved: String::from("/root/notes.txt"),
        },
        VmFileStatEntry {
            raw: String::from("src/main.rs"),
            resolved: String::from("/workspace/src/main.rs"),
        },
    ];
    let json = serde_json::to_string(&entries)?;
    let decoded: Vec<VmFileStatEntry> = serde_json::from_str(&json)?;
    assert_eq!(decoded, entries);
    Ok(())
}

#[test]
fn telemetry_report_roundtrip_and_missing_processes_default() -> Result<(), serde_json::Error> {
    let report = VmTelemetryReport {
        mem_total_bytes: Some(4_294_967_296),
        mem_available_bytes: Some(2_147_483_648),
        anon_bytes: Some(512_000_000),
        cache_bytes: Some(256_000_000),
        shmem_bytes: Some(32_000_000),
        tmpfs_bytes: Some(16_000_000),
        balloon_held_bytes: Some(1_073_741_824),
        mem_launched_bytes: Some(4_294_967_296),
        vm_available_bytes: Some(2_000_000_000),
        store_used_bytes: Some(100_000_000),
        store_total_bytes: Some(1_000_000_000),
        top_processes: vec![
            VmTelemetryProcess {
                pid: 42,
                name: String::from("rustc"),
                resident_bytes: 300_000_000,
            },
            VmTelemetryProcess {
                pid: 7,
                name: String::from("beamshift-agentd"),
                resident_bytes: 12_000_000,
            },
        ],
    };
    let json = serde_json::to_string(&report)?;
    let decoded: VmTelemetryReport = serde_json::from_str(&json)?;
    assert_eq!(decoded, report);

    let minimal: VmTelemetryReport = serde_json::from_str("{}")?;
    assert_eq!(minimal, VmTelemetryReport::default());
    Ok(())
}

#[test]
fn stream_and_write_status_roundtrip() {
    let stream_variants = [
        VmFileStreamStatus::Ok,
        VmFileStreamStatus::Partial,
        VmFileStreamStatus::Head,
        VmFileStreamStatus::NotModified,
        VmFileStreamStatus::RangeNotSatisfiable,
        VmFileStreamStatus::NotFound,
        VmFileStreamStatus::NotFile,
        VmFileStreamStatus::Forbidden,
        VmFileStreamStatus::TooLarge,
        VmFileStreamStatus::Error,
    ];
    for variant in stream_variants {
        assert_eq!(variant.as_str().parse::<VmFileStreamStatus>(), Ok(variant));
    }
    assert_eq!(
        "unexpected".parse::<VmFileStreamStatus>(),
        Err(UnknownVmFileStreamStatus)
    );

    let write_variants = [
        VmFileWriteStatus::Ok,
        VmFileWriteStatus::NoSpace,
        VmFileWriteStatus::Error,
    ];
    for variant in write_variants {
        assert_eq!(variant.as_str().parse::<VmFileWriteStatus>(), Ok(variant));
    }
    assert_eq!(
        "unexpected".parse::<VmFileWriteStatus>(),
        Err(UnknownVmFileWriteStatus)
    );
}
