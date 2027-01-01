// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::path::PathBuf;

use serde::Deserialize;

use super::{sample_host_files, sample_launch_spec, sample_toolchain_wire};
use crate::client::DaemonClientError;
use crate::protocol::{
    DaemonCapabilities, DaemonCapability, HostFileWire, LEGACY_WIRE_COMPAT_VERSION, LaunchSpecWire,
    RpcRequest, VmToolchainWire, encode_open_tab_host_files, resolve_open_tab_host_files,
};

#[derive(Deserialize)]
enum StrictLegacyV5RpcRequest {
    OpenTab(StrictLegacyV5OpenTab),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictLegacyV5OpenTab {
    tab_id: String,
    spec: Box<LaunchSpecWire>,
    cols: u16,
    rows: u16,
    clipboard_host_file: Option<PathBuf>,
    mcp_host_file: Option<PathBuf>,
    agentd_host_file: Option<PathBuf>,
    toolchain: Box<VmToolchainWire>,
}

#[derive(Deserialize)]
enum LenientLegacyV5RpcRequest {
    OpenTab(LenientLegacyV5OpenTab),
}

#[derive(Deserialize)]
struct LenientLegacyV5OpenTab {
    tab_id: String,
    clipboard_host_file: Option<PathBuf>,
    mcp_host_file: Option<PathBuf>,
    agentd_host_file: Option<PathBuf>,
}

#[derive(Deserialize)]
enum ObservedOpenTabRpcRequest {
    OpenTab(ObservedOpenTabWire),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ObservedOpenTabWire {
    tab_id: String,
    spec: Box<LaunchSpecWire>,
    cols: u16,
    rows: u16,
    host_files: Option<Vec<HostFileWire>>,
    clipboard_host_file: Option<PathBuf>,
    mcp_host_file: Option<PathBuf>,
    agentd_host_file: Option<PathBuf>,
    toolchain: Box<VmToolchainWire>,
}

#[test]
fn capability_round_trip_and_handshake_semantics() -> Result<(), Box<dyn Error>> {
    let cap = DaemonCapability::Unknown(String::from("future_mux_v2"));
    let encoded = serde_json::to_string(&cap)?;
    assert_eq!(encoded, r#""future_mux_v2""#);
    let decoded: DaemonCapability = serde_json::from_str(&encoded)?;
    assert_eq!(decoded, cap);

    let current = DaemonCapabilities::current_daemon();
    assert!(current.supports(&DaemonCapability::GenericHostFiles));
    assert!(current.supports(&DaemonCapability::TabHistorySlice));
    assert!(current.supports(&DaemonCapability::HostCommandEnv));
    assert!(current.supports(&DaemonCapability::VmToolchain));
    assert!(!DaemonCapabilities::legacy_baseline().supports(&DaemonCapability::TabHistorySlice));
    assert!(!DaemonCapabilities::legacy_baseline().supports(&DaemonCapability::HostCommandEnv));
    assert!(!DaemonCapabilities::legacy_baseline().supports(&DaemonCapability::VmToolchain));
    let tab_history_json = serde_json::to_string(&DaemonCapability::TabHistorySlice)?;
    assert_eq!(tab_history_json, r#""tab_history_slice""#);
    assert_eq!(
        serde_json::from_str::<DaemonCapability>(&tab_history_json)?,
        DaemonCapability::TabHistorySlice
    );
    let host_cmd_env_json = serde_json::to_string(&DaemonCapability::HostCommandEnv)?;
    assert_eq!(host_cmd_env_json, r#""host_command_env""#);
    assert_eq!(
        serde_json::from_str::<DaemonCapability>(&host_cmd_env_json)?,
        DaemonCapability::HostCommandEnv
    );
    let vm_toolchain_json = serde_json::to_string(&DaemonCapability::VmToolchain)?;
    assert_eq!(vm_toolchain_json, r#""vm_toolchain""#);
    assert_eq!(
        serde_json::from_str::<DaemonCapability>(&vm_toolchain_json)?,
        DaemonCapability::VmToolchain
    );
    let wire_json = serde_json::to_string(&current.to_wire())?;
    let round_tripped: Vec<DaemonCapability> = serde_json::from_str(&wire_json)?;
    assert_eq!(
        DaemonCapabilities::from_handshake(Some(round_tripped), None, 12)?,
        current
    );

    let empty = DaemonCapabilities::from_handshake(Some(Vec::new()), None, 12)?;
    assert_eq!(empty, DaemonCapabilities::default());
    assert!(!empty.supports(&DaemonCapability::Tabs));

    assert_eq!(
        DaemonCapabilities::from_handshake(None, Some(LEGACY_WIRE_COMPAT_VERSION), 12)?,
        DaemonCapabilities::legacy_baseline()
    );
    assert!(matches!(
        DaemonCapabilities::from_handshake(None, Some(4), 12),
        Err(DaemonClientError::IncompatibleLegacyDaemon {
            daemon_protocol_version: Some(4),
            daemon_pid: 12,
        })
    ));
    assert!(matches!(
        DaemonCapabilities::from_handshake(None, None, 12),
        Err(DaemonClientError::IncompatibleLegacyDaemon {
            daemon_protocol_version: None,
            daemon_pid: 12,
        })
    ));
    Ok(())
}

#[test]
fn open_tab_encodes_generic_and_legacy_host_files_when_supported() -> Result<(), Box<dyn Error>> {
    let mut files = sample_host_files();
    files.push(HostFileWire {
        env_var: String::from("BEAMSHIFT_EXTRA_HOST_FILE"),
        path: PathBuf::from("/run/extra.json"),
    });

    let (generic_wire, generic_legacy) =
        encode_open_tab_host_files(files.clone(), &DaemonCapabilities::current_daemon());
    assert_eq!(generic_wire, files);
    assert_eq!(
        generic_legacy.clipboard,
        Some(PathBuf::from("/run/cb.json"))
    );
    assert_eq!(generic_legacy.mcp, Some(PathBuf::from("/run/mcp.json")));
    assert_eq!(
        generic_legacy.agentd,
        Some(PathBuf::from("/run/agentd.json"))
    );

    let generic_req = RpcRequest::OpenTab {
        tab_id: String::from("t1"),
        spec: Box::new(sample_launch_spec().into()),
        cols: 80,
        rows: 24,
        host_files: generic_wire,
        clipboard_host_file: generic_legacy.clipboard,
        mcp_host_file: generic_legacy.mcp,
        agentd_host_file: generic_legacy.agentd,
        toolchain: Box::new(sample_toolchain_wire()),
    };
    let generic_json = serde_json::to_string(&generic_req)?;
    let ObservedOpenTabRpcRequest::OpenTab(observed) = serde_json::from_str(&generic_json)?;
    assert_eq!(observed.tab_id, "t1");
    assert_eq!(observed.cols, 80);
    assert_eq!(observed.rows, 24);
    assert!(matches!(*observed.spec, LaunchSpecWire::LaunchVm { .. }));
    assert_eq!(observed.toolchain.nix_bin, PathBuf::from("nix"));
    assert_eq!(observed.host_files, Some(files.clone()));
    assert_eq!(
        observed.clipboard_host_file,
        Some(PathBuf::from("/run/cb.json"))
    );
    assert_eq!(observed.mcp_host_file, Some(PathBuf::from("/run/mcp.json")));
    assert_eq!(
        observed.agentd_host_file,
        Some(PathBuf::from("/run/agentd.json"))
    );

    let LenientLegacyV5RpcRequest::OpenTab(downgraded_v5) = serde_json::from_str(&generic_json)?;
    assert_eq!(downgraded_v5.tab_id, "t1");
    assert_eq!(
        downgraded_v5.clipboard_host_file,
        Some(PathBuf::from("/run/cb.json"))
    );
    assert_eq!(
        downgraded_v5.mcp_host_file,
        Some(PathBuf::from("/run/mcp.json"))
    );
    assert_eq!(
        downgraded_v5.agentd_host_file,
        Some(PathBuf::from("/run/agentd.json"))
    );

    let decoded_generic: RpcRequest = serde_json::from_str(&generic_json)?;
    match decoded_generic {
        RpcRequest::OpenTab {
            host_files,
            clipboard_host_file,
            mcp_host_file,
            agentd_host_file,
            ..
        } => {
            assert_eq!(
                resolve_open_tab_host_files(
                    host_files,
                    clipboard_host_file,
                    mcp_host_file,
                    agentd_host_file,
                ),
                files
            );
        }
        other => return Err(format!("expected OpenTab, got {other:?}").into()),
    }
    Ok(())
}

#[test]
fn open_tab_encodes_legacy_host_files_for_v5_daemon() -> Result<(), Box<dyn Error>> {
    let mut files = sample_host_files();
    files.push(HostFileWire {
        env_var: String::from("BEAMSHIFT_EXTRA_HOST_FILE"),
        path: PathBuf::from("/run/extra.json"),
    });

    let (legacy_wire, legacy_fields) =
        encode_open_tab_host_files(files, &DaemonCapabilities::legacy_baseline());
    assert!(legacy_wire.is_empty());
    assert_eq!(legacy_fields.clipboard, Some(PathBuf::from("/run/cb.json")));
    assert_eq!(legacy_fields.mcp, Some(PathBuf::from("/run/mcp.json")));
    assert_eq!(
        legacy_fields.agentd,
        Some(PathBuf::from("/run/agentd.json"))
    );

    let legacy_req = RpcRequest::OpenTab {
        tab_id: String::from("t2"),
        spec: Box::new(sample_launch_spec().into()),
        cols: 80,
        rows: 24,
        host_files: legacy_wire,
        clipboard_host_file: legacy_fields.clipboard,
        mcp_host_file: legacy_fields.mcp,
        agentd_host_file: legacy_fields.agentd,
        toolchain: Box::new(sample_toolchain_wire()),
    };
    let legacy_json = serde_json::to_string(&legacy_req)?;
    let StrictLegacyV5RpcRequest::OpenTab(strict_v5) = serde_json::from_str(&legacy_json)?;
    assert_eq!(strict_v5.tab_id, "t2");
    assert_eq!(strict_v5.cols, 80);
    assert_eq!(strict_v5.rows, 24);
    assert_eq!(
        strict_v5.clipboard_host_file,
        Some(PathBuf::from("/run/cb.json"))
    );
    assert_eq!(
        strict_v5.mcp_host_file,
        Some(PathBuf::from("/run/mcp.json"))
    );
    assert_eq!(
        strict_v5.agentd_host_file,
        Some(PathBuf::from("/run/agentd.json"))
    );
    assert!(matches!(*strict_v5.spec, LaunchSpecWire::LaunchVm { .. }));
    assert_eq!(strict_v5.toolchain.nix_bin, PathBuf::from("nix"));

    let partial_legacy_req = RpcRequest::OpenTab {
        tab_id: String::from("t3"),
        spec: Box::new(sample_launch_spec().into()),
        cols: 80,
        rows: 24,
        host_files: Vec::new(),
        clipboard_host_file: Some(PathBuf::from("/run/cb.json")),
        mcp_host_file: None,
        agentd_host_file: None,
        toolchain: Box::new(sample_toolchain_wire()),
    };
    let partial_legacy_json = serde_json::to_string(&partial_legacy_req)?;
    let StrictLegacyV5RpcRequest::OpenTab(strict_partial_v5) =
        serde_json::from_str(&partial_legacy_json)?;
    assert_eq!(
        strict_partial_v5.clipboard_host_file,
        Some(PathBuf::from("/run/cb.json"))
    );
    assert_eq!(strict_partial_v5.mcp_host_file, None);
    assert_eq!(strict_partial_v5.agentd_host_file, None);
    Ok(())
}
