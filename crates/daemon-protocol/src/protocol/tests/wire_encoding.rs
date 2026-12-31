// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::path::PathBuf;

use beamshift_guest_wire::{
    AGENTD_HOST_FILE_ENV_VAR, CLIPBOARD_HOST_FILE_ENV_VAR, MCP_HOST_FILE_ENV_VAR,
};
use serde::Deserialize;

use crate::protocol::{
    ClientHello, DaemonCapabilities, DaemonCapability, DaemonErrorWire, DaemonReady,
    HostCommandDecisionWire, HostCommandRequestWire, HostFileWire, HostPromptWire,
    InvalidHostFileReasonWire, LEGACY_WIRE_COMPAT_VERSION, LaunchSpecWire, RpcRequest, RpcResponse,
    ServerEvent, SubscribeTabInit, TabMetaWire, TabStreamInbound, TabStreamOutbound,
    VmToolchainWire, resolve_open_tab_host_files,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CapabilityOnlyDaemonReady {
    daemon_pid: u32,
    capabilities: Vec<DaemonCapability>,
}

#[test]
fn decodes_legacy_v5_payloads_and_infers_legacy_baseline() -> Result<(), Box<dyn Error>> {
    let ready: DaemonReady = serde_json::from_str(r#"{"protocol_version":5,"daemon_pid":4242}"#)?;
    assert_eq!(ready.protocol_version, Some(LEGACY_WIRE_COMPAT_VERSION));
    assert_eq!(ready.daemon_pid, 4242);
    assert_eq!(ready.capabilities, None);
    let ready_caps = DaemonCapabilities::from_handshake(
        ready.capabilities,
        ready.protocol_version,
        ready.daemon_pid,
    )?;
    assert_eq!(ready_caps, DaemonCapabilities::legacy_baseline());
    assert!(ready_caps.supports(&DaemonCapability::Tabs));
    assert!(ready_caps.supports(&DaemonCapability::VmLaunch));
    assert!(ready_caps.supports(&DaemonCapability::TabScroll));
    assert!(ready_caps.supports(&DaemonCapability::StopVm));
    assert!(ready_caps.supports(&DaemonCapability::ClipboardBridge));
    assert!(ready_caps.supports(&DaemonCapability::HostCommands));
    assert!(!ready_caps.supports(&DaemonCapability::GenericHostFiles));

    let pong: RpcResponse =
        serde_json::from_str(r#"{"Pong":{"protocol_version":5,"daemon_pid":4242}}"#)?;
    match pong {
        RpcResponse::Pong {
            protocol_version,
            daemon_pid,
            capabilities,
            build_hash,
        } => {
            assert_eq!(protocol_version, Some(5));
            assert_eq!(daemon_pid, 4242);
            assert_eq!(build_hash, None);
            assert_eq!(
                DaemonCapabilities::from_handshake(capabilities, protocol_version, daemon_pid)?,
                DaemonCapabilities::legacy_baseline()
            );
        }
        other => return Err(format!("expected Pong, got {other:?}").into()),
    }

    let welcome: ServerEvent = serde_json::from_str(
        r#"{"Welcome":{"protocol_version":5,"daemon_pid":4242,"live_tabs":[],"background_boots":[],"pending_host_commands":[]}}"#,
    )?;
    match welcome {
        ServerEvent::Welcome {
            protocol_version,
            daemon_pid,
            capabilities,
            build_hash,
            live_tabs,
            background_boots,
            pending_host_commands,
        } => {
            assert_eq!(protocol_version, Some(5));
            assert_eq!(daemon_pid, 4242);
            assert_eq!(build_hash, None);
            assert_eq!(
                DaemonCapabilities::from_handshake(capabilities, protocol_version, daemon_pid)?,
                DaemonCapabilities::legacy_baseline()
            );
            assert!(live_tabs.is_empty());
            assert!(background_boots.is_empty());
            assert!(pending_host_commands.is_empty());
        }
        other => return Err(format!("expected Welcome, got {other:?}").into()),
    }

    let legacy_open_tab: RpcRequest = serde_json::from_str(
        r#"{"OpenTab":{"tab_id":"t1","spec":{"LaunchVm":{"owner":{"Project":{"project_id":"p1"}},"workdir":"/work","git_repo_dir":null,"entrypoint":null,"label":"vm"}},"cols":80,"rows":24,"clipboard_host_file":"/tmp/cb","mcp_host_file":"/tmp/mcp","agentd_host_file":"/tmp/agentd","toolchain":{"agentic_vm_flake":null,"vm_flake_attr":null,"launcher_bin":null,"attach_bin":null,"manager_bin":null,"nix_bin":"nix"}}}"#,
    )?;
    assert_legacy_open_tab_host_files(legacy_open_tab)
}

fn assert_legacy_open_tab_host_files(legacy_open_tab: RpcRequest) -> Result<(), Box<dyn Error>> {
    match legacy_open_tab {
        RpcRequest::OpenTab {
            host_files,
            clipboard_host_file,
            mcp_host_file,
            agentd_host_file,
            ..
        } => {
            assert!(host_files.is_empty());
            let resolved = resolve_open_tab_host_files(
                host_files,
                clipboard_host_file,
                mcp_host_file,
                agentd_host_file,
            );
            assert_eq!(
                resolved,
                vec![
                    HostFileWire {
                        env_var: String::from(CLIPBOARD_HOST_FILE_ENV_VAR),
                        path: PathBuf::from("/tmp/cb"),
                    },
                    HostFileWire {
                        env_var: String::from(MCP_HOST_FILE_ENV_VAR),
                        path: PathBuf::from("/tmp/mcp"),
                    },
                    HostFileWire {
                        env_var: String::from(AGENTD_HOST_FILE_ENV_VAR),
                        path: PathBuf::from("/tmp/agentd"),
                    },
                ]
            );
        }
        other => return Err(format!("expected OpenTab, got {other:?}").into()),
    }
    Ok(())
}

#[test]
fn decodes_future_payloads_with_extra_fields() -> Result<(), Box<dyn Error>> {
    let ready: DaemonReady = serde_json::from_str(
        r#"{"daemon_pid":99,"capabilities":["tabs","generic_host_files","future_mux_v2"],"future_field":{"nested":true}}"#,
    )?;
    assert_eq!(ready.protocol_version, None);
    assert_eq!(ready.daemon_pid, 99);
    let caps = DaemonCapabilities::from_handshake(
        ready.capabilities.clone(),
        ready.protocol_version,
        ready.daemon_pid,
    )?;
    assert!(caps.supports(&DaemonCapability::Tabs));
    assert!(caps.supports(&DaemonCapability::GenericHostFiles));
    assert!(caps.supports(&DaemonCapability::Unknown(String::from("future_mux_v2"))));
    assert!(!caps.supports(&DaemonCapability::Unknown(String::from("other_cap"))));
    assert!(!caps.supports(&DaemonCapability::StopVm));

    let re_encoded_ready = serde_json::to_string(&ready)?;
    let cap_only: CapabilityOnlyDaemonReady = serde_json::from_str(&re_encoded_ready)?;
    assert_eq!(cap_only.daemon_pid, 99);
    assert_eq!(cap_only.capabilities.len(), 3);

    let pong: RpcResponse = serde_json::from_str(
        r#"{"Pong":{"daemon_pid":99,"capabilities":["tabs","future_mux_v2"],"extra_flag":true}}"#,
    )?;
    assert!(matches!(
        pong,
        RpcResponse::Pong {
            protocol_version: None,
            daemon_pid: 99,
            ..
        }
    ));

    let welcome: ServerEvent = serde_json::from_str(
        r#"{"Welcome":{"daemon_pid":99,"capabilities":["tabs","future_mux_v2"],"live_tabs":[{"id":"tab-1","owner":{"Project":{"project_id":"p1"}},"kind":"Vm","label":"vm","state":"Running","created_at":42,"extra_tab_field":42}],"future_section":[1,2,3]}}"#,
    )?;
    match welcome {
        ServerEvent::Welcome {
            protocol_version,
            daemon_pid,
            capabilities,
            live_tabs,
            ..
        } => {
            assert_eq!(protocol_version, None);
            assert_eq!(daemon_pid, 99);
            assert!(
                DaemonCapabilities::from_handshake(capabilities, protocol_version, daemon_pid)?
                    .supports(&DaemonCapability::Unknown(String::from("future_mux_v2")))
            );
            assert_eq!(live_tabs.len(), 1);
            assert_eq!(live_tabs[0].id, "tab-1");
            assert_eq!(live_tabs[0].label, "vm");
            assert_eq!(live_tabs[0].created_at, 42);
        }
        other => return Err(format!("expected Welcome, got {other:?}").into()),
    }

    let tab_meta: TabMetaWire = serde_json::from_str(
        r#"{"id":"t1","owner":{"Project":{"project_id":"p1"}},"kind":"Local","label":"shell","state":"Running","created_at":123,"future_metadata":"ignored"}"#,
    )?;
    assert_eq!(tab_meta.id, "t1");
    assert_eq!(tab_meta.label, "shell");
    assert_eq!(tab_meta.entrypoint, None);
    assert_eq!(tab_meta.vm_id, None);
    assert_eq!(tab_meta.workdir, None);
    assert_eq!(tab_meta.title, None);
    assert_eq!(tab_meta.created_at, 123);

    let host_cmd: HostCommandRequestWire = serde_json::from_str(
        r#"{"id":"req-1","vm_id":"vm-1","project":"proj","cwd":"/work","description":"desc","reason":"why","command":"echo hi","detached":false,"future_priority":5}"#,
    )?;
    assert_eq!(host_cmd.id, "req-1");
    assert!(!host_cmd.detached);
    assert_eq!(host_cmd.prompt, None);

    let future_open_tab: RpcRequest = serde_json::from_str(
        r#"{"OpenTab":{"tab_id":"t2","spec":{"LocalShell":{"project_id":"p1","project_path":"/tmp","label":"shell"}},"cols":100,"rows":30,"host_files":[{"env_var":"BEAMSHIFT_CUSTOM_HOST_FILE","path":"/run/custom"}],"toolchain":{"nix_bin":"nix"},"future_option":true}}"#,
    )?;
    match future_open_tab {
        RpcRequest::OpenTab {
            host_files,
            toolchain,
            ..
        } => {
            assert_eq!(
                host_files,
                vec![HostFileWire {
                    env_var: String::from("BEAMSHIFT_CUSTOM_HOST_FILE"),
                    path: PathBuf::from("/run/custom"),
                }]
            );
            assert_eq!(toolchain.nix_bin, PathBuf::from("nix"));
            assert_eq!(toolchain.launcher_bin, None);
        }
        other => return Err(format!("expected OpenTab, got {other:?}").into()),
    }
    Ok(())
}

#[test]
fn decodes_unknown_wire_variants_and_formats_structured_errors() -> Result<(), Box<dyn Error>> {
    assert_eq!(
        serde_json::from_str::<ServerEvent>(r#"{"FutureEvent":{"x":1}}"#)?,
        ServerEvent::Unknown
    );
    assert_eq!(
        serde_json::from_str::<ServerEvent>(r#""FutureUnitEvent""#)?,
        ServerEvent::Unknown
    );
    assert_eq!(
        serde_json::from_str::<ClientHello>(r#"{"Rpc":{"FutureRpc":{"a":1}}}"#)?,
        ClientHello::Rpc(RpcRequest::Unknown {
            variant: String::from("FutureRpc"),
        })
    );
    assert_eq!(
        serde_json::from_str::<ClientHello>(r#"{"FutureHello":{"v":2}}"#)?,
        ClientHello::Unknown {
            variant: String::from("FutureHello"),
        }
    );
    assert_eq!(
        serde_json::from_str::<RpcResponse>(r#"{"FutureReply":{"ok":true}}"#)?,
        RpcResponse::Unknown {
            variant: String::from("FutureReply"),
        }
    );
    assert_eq!(
        serde_json::from_str::<RpcResponse>(r#""FutureUnitReply""#)?,
        RpcResponse::Unknown {
            variant: String::from("FutureUnitReply"),
        }
    );
    assert_eq!(
        serde_json::from_str::<SubscribeTabInit>(r#"{"FutureInit":{"ok":true}}"#)?,
        SubscribeTabInit::Unknown {
            variant: String::from("FutureInit"),
        }
    );
    assert_eq!(
        serde_json::from_str::<TabStreamOutbound>(r#"{"FutureFrame":{"bytes":[]}}"#)?,
        TabStreamOutbound::Unknown
    );
    assert_eq!(
        serde_json::from_str::<TabStreamInbound>(r#"{"FutureAction":{"v":1}}"#)?,
        TabStreamInbound::Unknown
    );
    let fetch_history = TabStreamInbound::FetchHistoryLines {
        start_line: 10,
        end_line: 42,
    };
    let encoded_fetch = serde_json::to_string(&fetch_history)?;
    assert_eq!(
        serde_json::from_str::<TabStreamInbound>(&encoded_fetch)?,
        fetch_history
    );

    let unknown_err: DaemonErrorWire = serde_json::from_str(r#"{"FutureError":{"code":99}}"#)?;
    assert_eq!(
        unknown_err,
        DaemonErrorWire::Unknown {
            variant: String::from("FutureError"),
        }
    );
    assert_eq!(
        unknown_err.to_string(),
        "terminal daemon returned an unrecognized error (FutureError)"
    );

    let unsupported = DaemonErrorWire::Unsupported {
        operation: String::from("FutureRpc"),
    };
    let encoded_unsupported = serde_json::to_string(&unsupported)?;
    assert_eq!(
        serde_json::from_str::<DaemonErrorWire>(&encoded_unsupported)?,
        unsupported
    );
    assert_eq!(
        unsupported.to_string(),
        "terminal daemon does not support FutureRpc"
    );

    let invalid_host_file = DaemonErrorWire::InvalidHostFile {
        env_var: String::from("PATH"),
        reason: InvalidHostFileReasonWire::InvalidEnvVarName,
    };
    let encoded_invalid = serde_json::to_string(&invalid_host_file)?;
    assert_eq!(
        serde_json::from_str::<DaemonErrorWire>(&encoded_invalid)?,
        invalid_host_file
    );
    let future_reason: DaemonErrorWire = serde_json::from_str(
        r#"{"InvalidHostFile":{"env_var":"BEAMSHIFT_X_HOST_FILE","reason":"FutureReason"}}"#,
    )?;
    assert_eq!(
        future_reason,
        DaemonErrorWire::InvalidHostFile {
            env_var: String::from("BEAMSHIFT_X_HOST_FILE"),
            reason: InvalidHostFileReasonWire::Unknown,
        }
    );
    Ok(())
}

#[test]
fn rejects_malformed_known_variants_multi_key_objects_and_missing_required_fields() {
    assert!(serde_json::from_str::<ServerEvent>(r#"{"Welcome":{"daemon_pid":"bad"}}"#).is_err());
    assert!(
        serde_json::from_str::<RpcRequest>(r#"{"Resize":{"tab_id":"t","cols":"bad","rows":24}}"#)
            .is_err()
    );
    assert!(serde_json::from_str::<RpcRequest>(r#""Resize""#).is_err());
    assert!(serde_json::from_str::<RpcRequest>(r#"{"Ping":{"unexpected":1}}"#).is_err());
    assert!(serde_json::from_str::<RpcResponse>(r#""Tabs""#).is_err());
    assert!(serde_json::from_str::<RpcResponse>(r#"{"Tabs":"not-an-array"}"#).is_err());
    assert!(serde_json::from_str::<SubscribeTabInit>(r#"{"Ready":{}}"#).is_err());

    assert!(serde_json::from_str::<ServerEvent>(r#"{"TabsChanged":null,"Extra":1}"#).is_err());
    assert!(serde_json::from_str::<ServerEvent>(r#"{"FutureA":1,"FutureB":2}"#).is_err());
    assert!(serde_json::from_str::<RpcRequest>(r#"{"FutureA":1,"FutureB":2}"#).is_err());
    assert!(serde_json::from_str::<RpcResponse>("{}").is_err());

    assert!(serde_json::from_str::<HostCommandRequestWire>(r#"{"id":"req-1"}"#).is_err());
    assert!(
        serde_json::from_str::<HostCommandRequestWire>(
            r#"{"id":"req-1","vm_id":"vm-1","project":"p","cwd":"/","description":"d","reason":"r","command":"c"}"#
        )
        .is_err()
    );
    assert!(serde_json::from_str::<HostPromptWire>(r#"{"kind":"Input"}"#).is_err());
    assert!(serde_json::from_str::<HostCommandDecisionWire>(r#"{"Deny":{}}"#).is_err());
    assert!(serde_json::from_str::<HostCommandDecisionWire>(r#"{"Answer":{}}"#).is_err());
    assert!(
        serde_json::from_str::<TabMetaWire>(
            r#"{"id":"t1","owner":{"Project":{"project_id":"p1"}},"kind":"Local","state":"Running","created_at":1}"#
        )
        .is_err()
    );
    assert!(
        serde_json::from_str::<LaunchSpecWire>(
            r#"{"LocalShell":{"project_id":"p1","project_path":"/tmp"}}"#
        )
        .is_err()
    );
    assert!(serde_json::from_str::<VmToolchainWire>("{}").is_err());
    assert!(serde_json::from_str::<DaemonErrorWire>(r#"{"CommandFailed":{}}"#).is_err());
    assert!(serde_json::from_str::<DaemonErrorWire>(r#"{"TabNotFound":{}}"#).is_err());
    assert!(serde_json::from_str::<DaemonErrorWire>(r#"{"Unsupported":{}}"#).is_err());
    assert!(
        serde_json::from_str::<DaemonErrorWire>(r#"{"InvalidTerminalSize":{"cols":80}}"#).is_err()
    );
    assert!(serde_json::from_str::<ClientHello>(r#"{"AttachServer":{"server_id":"s1"}}"#).is_err());
    assert!(
        serde_json::from_str::<RpcRequest>(
            r#"{"OpenTab":{"tab_id":"t2","spec":{"LocalShell":{"project_id":"p1","project_path":"/tmp","label":"shell"}},"cols":80,"rows":24}}"#
        )
        .is_err()
    );
}

#[test]
fn refuses_to_serialize_unknown_wire_variants() {
    assert!(
        serde_json::to_string(&ClientHello::Unknown {
            variant: String::from("X"),
        })
        .is_err()
    );
    assert!(
        serde_json::to_string(&RpcRequest::Unknown {
            variant: String::from("X"),
        })
        .is_err()
    );
    assert!(
        serde_json::to_string(&RpcResponse::Unknown {
            variant: String::from("X"),
        })
        .is_err()
    );
    assert!(
        serde_json::to_string(&SubscribeTabInit::Unknown {
            variant: String::from("X"),
        })
        .is_err()
    );
    assert!(serde_json::to_string(&TabStreamOutbound::Unknown).is_err());
    assert!(serde_json::to_string(&TabStreamInbound::Unknown).is_err());
    assert!(serde_json::to_string(&ServerEvent::Unknown).is_err());
    assert!(serde_json::to_string(&InvalidHostFileReasonWire::Unknown).is_err());
    assert!(
        serde_json::to_string(&DaemonErrorWire::Unknown {
            variant: String::from("X"),
        })
        .is_err()
    );
}

#[test]
fn daemon_build_hash_roundtrips_in_ready_pong_and_welcome() -> Result<(), Box<dyn Error>> {
    let ready = DaemonReady {
        protocol_version: Some(LEGACY_WIRE_COMPAT_VERSION),
        daemon_pid: 77,
        capabilities: Some(DaemonCapabilities::current_daemon().to_wire()),
        build_hash: Some(String::from("daemon-hash-1")),
    };
    let ready_json = serde_json::to_string(&ready)?;
    assert_eq!(serde_json::from_str::<DaemonReady>(&ready_json)?, ready);

    let pong = RpcResponse::Pong {
        protocol_version: Some(LEGACY_WIRE_COMPAT_VERSION),
        daemon_pid: 77,
        capabilities: Some(DaemonCapabilities::current_daemon().to_wire()),
        build_hash: Some(String::from("daemon-hash-1")),
    };
    let pong_json = serde_json::to_string(&pong)?;
    assert_eq!(serde_json::from_str::<RpcResponse>(&pong_json)?, pong);

    let welcome = ServerEvent::Welcome {
        protocol_version: Some(LEGACY_WIRE_COMPAT_VERSION),
        daemon_pid: 77,
        capabilities: Some(DaemonCapabilities::current_daemon().to_wire()),
        build_hash: Some(String::from("daemon-hash-1")),
        live_tabs: Vec::new(),
        background_boots: Vec::new(),
        pending_host_commands: Vec::new(),
    };
    let welcome_json = serde_json::to_string(&welcome)?;
    assert_eq!(serde_json::from_str::<ServerEvent>(&welcome_json)?, welcome);
    Ok(())
}

#[test]
fn host_command_launch_spec_and_host_login_owner_roundtrip() -> Result<(), Box<dyn Error>> {
    use beamshift_contracts::HarnessId;
    use beamshift_core::terminal::{LaunchSpec, TabOwner};

    use crate::protocol::TabOwnerWire;

    let harness = HarnessId::parse("pi")?;
    let spec = LaunchSpec::HostCommand {
        owner: TabOwner::HostLogin {
            harness: harness.clone(),
        },
        program: PathBuf::from("nix"),
        args: vec![
            String::from("run"),
            String::from("github:xdevs23/beamshift#harness-pi"),
            String::from("--"),
            String::from("auth"),
            String::from("login"),
            String::from("my gw"),
        ],
        env: Vec::new(),
        workdir: String::from("/home/tester"),
        label: String::from("Pi login (my gw)"),
    };

    let wire: LaunchSpecWire = spec.clone().into();
    let encoded = serde_json::to_string(&wire)?;
    assert!(!encoded.contains("\"env\""));
    let decoded_wire: LaunchSpecWire = serde_json::from_str(&encoded)?;
    assert_eq!(decoded_wire, wire);
    let roundtripped: LaunchSpec = decoded_wire.into();
    assert_eq!(roundtripped, spec);

    let legacy_without_env: LaunchSpecWire = serde_json::from_str(
        r#"{"HostCommand":{"owner":{"HostLogin":{"harness":"agy"}},"program":"nix","args":["run"],"workdir":"/home/tester","label":"Antigravity login"}}"#,
    )?;
    assert_eq!(
        legacy_without_env,
        LaunchSpecWire::HostCommand {
            owner: TabOwnerWire::HostLogin {
                harness: HarnessId::parse("agy")?,
            },
            program: PathBuf::from("nix"),
            args: vec![String::from("run")],
            env: Vec::new(),
            workdir: String::from("/home/tester"),
            label: String::from("Antigravity login"),
        }
    );

    let spec_with_env = LaunchSpec::HostCommand {
        owner: TabOwner::HostLogin {
            harness: HarnessId::parse("agy")?,
        },
        program: PathBuf::from("nix"),
        args: vec![
            String::from("run"),
            String::from("github:xdevs23/beamshift#harness-agy"),
            String::from("--"),
            String::from("login"),
        ],
        env: vec![(
            String::from("AGY_CLI_FORCE_FILE_TOKEN_STORAGE"),
            String::from("1"),
        )],
        workdir: String::from("/home/tester"),
        label: String::from("Antigravity login"),
    };
    let wire_with_env: LaunchSpecWire = spec_with_env.clone().into();
    let encoded_with_env = serde_json::to_string(&wire_with_env)?;
    let decoded_with_env: LaunchSpecWire = serde_json::from_str(&encoded_with_env)?;
    assert_eq!(decoded_with_env, wire_with_env);
    let roundtripped_with_env: LaunchSpec = decoded_with_env.into();
    assert_eq!(roundtripped_with_env, spec_with_env);

    let owner_wire: TabOwnerWire = TabOwner::HostLogin { harness }.into();
    let owner_json = serde_json::to_string(&owner_wire)?;
    let decoded_owner: TabOwnerWire = serde_json::from_str(&owner_json)?;
    assert_eq!(decoded_owner, owner_wire);
    Ok(())
}

#[test]
fn tab_released_event_roundtrips_with_owner_and_accepts_legacy_payload()
-> Result<(), Box<dyn Error>> {
    use crate::protocol::TabOwnerWire;

    let with_owner = ServerEvent::TabReleased {
        tab_id: String::from("tab-42"),
        owner: Some(TabOwnerWire::Project {
            project_id: String::from("proj-42"),
        }),
    };
    let encoded = serde_json::to_string(&with_owner)?;
    assert_eq!(serde_json::from_str::<ServerEvent>(&encoded)?, with_owner);

    let legacy_without_owner: ServerEvent =
        serde_json::from_str(r#"{"TabReleased":{"tab_id":"tab-legacy"}}"#)?;
    assert_eq!(
        legacy_without_owner,
        ServerEvent::TabReleased {
            tab_id: String::from("tab-legacy"),
            owner: None,
        }
    );

    let closed = ServerEvent::TabClosed {
        tab_id: String::from("tab-43"),
        owner: TabOwnerWire::Project {
            project_id: String::from("proj-43"),
        },
    };
    let encoded_closed = serde_json::to_string(&closed)?;
    assert_eq!(
        serde_json::from_str::<ServerEvent>(&encoded_closed)?,
        closed
    );
    Ok(())
}
