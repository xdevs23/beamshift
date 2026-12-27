// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::path::PathBuf;

use beamshift_contracts::{ClipboardOp, TermServerMessage};
use beamshift_core::host_command::{HostCommandDecision, HostCommandId};
use beamshift_core::terminal::{TabId, TerminalSize};
use serde::{Deserialize, Serialize};
use tokio::net::UnixListener;

use super::{
    TempDataDir, sample_host_files, sample_launch_spec, sample_tab_meta_wire, sample_toolchain_wire,
};
use crate::client::{
    AttachmentUpdate, DaemonClient, DaemonClientError, DaemonEvent, TabStreamMessage,
};
use crate::frame::{FrameReader, FrameWriter};
use crate::protocol::{
    DaemonCapabilities, DaemonCapability, HostFileWire, LEGACY_WIRE_COMPAT_VERSION, RpcResponse,
    ServerEvent, SubscribeTabInit, TabStreamOutbound,
};
use crate::run_dir::RunDirectory;

#[derive(Deserialize)]
enum ObservedClientHello {
    Rpc(ObservedRpc),
    AttachServer { protocol_version: u32 },
    SubscribeTab { tab_id: String },
}

#[derive(Deserialize)]
enum ObservedRpc {
    Ping,
    ListTabs {},
    OpenTab(ObservedOpenTab),
}

#[derive(Deserialize)]
struct ObservedOpenTab {
    #[serde(default)]
    host_files: Option<Vec<HostFileWire>>,
    #[serde(default)]
    clipboard_host_file: Option<PathBuf>,
    #[serde(default)]
    mcp_host_file: Option<PathBuf>,
    #[serde(default)]
    agentd_host_file: Option<PathBuf>,
}

#[derive(Serialize)]
enum LegacyPong {
    Pong {
        protocol_version: u32,
        daemon_pid: u32,
    },
}

#[derive(Serialize)]
enum LegacyWelcome {
    Welcome {
        protocol_version: u32,
        daemon_pid: u32,
        live_tabs: Vec<()>,
        background_boots: Vec<()>,
        pending_host_commands: Vec<()>,
    },
}

#[derive(Serialize)]
enum FuturePong {
    Pong {
        daemon_pid: u32,
        capabilities: Vec<&'static str>,
        extra: u8,
    },
}

#[derive(Serialize)]
enum FutureWelcome {
    Welcome {
        daemon_pid: u32,
        capabilities: Vec<&'static str>,
        live_tabs: Vec<()>,
        background_boots: Vec<()>,
        pending_host_commands: Vec<()>,
    },
}

#[derive(Serialize)]
enum FutureSyntheticEvent {
    FutureEvent { x: u8 },
}

#[derive(Serialize)]
enum FutureSyntheticStreamFrame {
    FutureFrame { seq: u8 },
}

#[tokio::test]
async fn client_interoperates_with_legacy_v5_daemon() -> Result<(), Box<dyn Error>> {
    let dir = TempDataDir::new()?;
    let run_dir = RunDirectory::new(&dir.path());
    run_dir.create()?;
    let listener = UnixListener::bind(run_dir.socket_path())?;

    let server = tokio::spawn(async move {
        let mut observed_legacy_open_tab = false;
        for _ in 0..3 {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let (read_half, write_half) = stream.into_split();
            let mut reader = FrameReader::new(read_half);
            let mut writer = FrameWriter::new(write_half);
            let Ok(Some(hello)) = reader.read::<ObservedClientHello>().await else {
                break;
            };
            match hello {
                ObservedClientHello::Rpc(ObservedRpc::Ping) => {
                    let reply = LegacyPong::Pong {
                        protocol_version: LEGACY_WIRE_COMPAT_VERSION,
                        daemon_pid: 77,
                    };
                    if writer.write(&reply).await.is_err() {
                        break;
                    }
                }
                ObservedClientHello::AttachServer { protocol_version } => {
                    assert_eq!(protocol_version, LEGACY_WIRE_COMPAT_VERSION);
                    let reply = LegacyWelcome::Welcome {
                        protocol_version: LEGACY_WIRE_COMPAT_VERSION,
                        daemon_pid: 77,
                        live_tabs: Vec::new(),
                        background_boots: Vec::new(),
                        pending_host_commands: Vec::new(),
                    };
                    if writer.write(&reply).await.is_err() {
                        break;
                    }
                }
                ObservedClientHello::Rpc(ObservedRpc::OpenTab(open)) => {
                    assert!(open.host_files.is_none());
                    assert_eq!(
                        open.clipboard_host_file,
                        Some(PathBuf::from("/run/cb.json"))
                    );
                    assert_eq!(open.mcp_host_file, Some(PathBuf::from("/run/mcp.json")));
                    assert_eq!(
                        open.agentd_host_file,
                        Some(PathBuf::from("/run/agentd.json"))
                    );
                    observed_legacy_open_tab = true;
                    if writer
                        .write(&RpcResponse::OpenedTab(sample_tab_meta_wire("tab-legacy")))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                ObservedClientHello::Rpc(ObservedRpc::ListTabs {})
                | ObservedClientHello::SubscribeTab { .. } => break,
            }
        }
        observed_legacy_open_tab
    });

    let client = DaemonClient::connect_or_spawn(
        dir.path(),
        PathBuf::from("/nonexistent-daemon"),
        sample_toolchain_wire(),
    )
    .await?;
    assert_eq!(client.capabilities(), DaemonCapabilities::legacy_baseline());
    assert!(!client.supports(DaemonCapability::GenericHostFiles));
    assert!(client.supports(DaemonCapability::TabScroll));

    let attachment = client.attach_server("srv-1").await?;
    assert_eq!(
        attachment.capabilities,
        DaemonCapabilities::legacy_baseline()
    );
    assert!(
        !attachment
            .capabilities
            .supports(&DaemonCapability::GenericHostFiles)
    );

    let Some(size) = TerminalSize::new(80, 24) else {
        return Err("invalid test terminal size".into());
    };
    let meta = client
        .open_tab(
            TabId::new("tab-legacy"),
            sample_launch_spec(),
            size,
            sample_host_files(),
        )
        .await?;
    assert_eq!(meta.id.as_str(), "tab-legacy");
    assert!(server.await?);
    Ok(())
}

#[tokio::test]
async fn client_rejects_pre_v5_daemon_without_capabilities() -> Result<(), Box<dyn Error>> {
    let dir = TempDataDir::new()?;
    let run_dir = RunDirectory::new(&dir.path());
    run_dir.create()?;
    let listener = UnixListener::bind(run_dir.socket_path())?;

    let server = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return false;
        };
        let (read_half, write_half) = stream.into_split();
        let mut reader = FrameReader::new(read_half);
        let mut writer = FrameWriter::new(write_half);
        if let Ok(Some(ObservedClientHello::Rpc(ObservedRpc::Ping))) = reader.read().await {
            let reply = LegacyPong::Pong {
                protocol_version: 4,
                daemon_pid: 55,
            };
            return writer.write(&reply).await.is_ok();
        }
        false
    });

    let outcome = DaemonClient::connect_or_spawn(
        dir.path(),
        PathBuf::from("/nonexistent-daemon"),
        sample_toolchain_wire(),
    )
    .await;
    assert!(matches!(
        outcome,
        Err(DaemonClientError::IncompatibleLegacyDaemon {
            daemon_protocol_version: Some(4),
            daemon_pid: 55,
        })
    ));
    assert!(server.await?);
    Ok(())
}

async fn serve_future_daemon(listener: UnixListener) -> bool {
    let mut saw_generic_open_tab = false;
    for _ in 0..5 {
        let Ok((stream, _)) = listener.accept().await else {
            break;
        };
        let (read_half, write_half) = stream.into_split();
        let mut reader = FrameReader::new(read_half);
        let mut writer = FrameWriter::new(write_half);
        let Ok(Some(hello)) = reader.read::<ObservedClientHello>().await else {
            break;
        };
        match hello {
            ObservedClientHello::Rpc(ObservedRpc::Ping) => {
                let reply = FuturePong::Pong {
                    daemon_pid: 88,
                    capabilities: vec!["tabs", "vm_launch", "generic_host_files", "future_mux_v2"],
                    extra: 1,
                };
                if writer.write(&reply).await.is_err() {
                    break;
                }
            }
            ObservedClientHello::AttachServer { .. } => {
                let welcome = FutureWelcome::Welcome {
                    daemon_pid: 88,
                    capabilities: vec!["tabs", "vm_launch", "generic_host_files", "future_mux_v2"],
                    live_tabs: Vec::new(),
                    background_boots: Vec::new(),
                    pending_host_commands: Vec::new(),
                };
                let future_event = FutureSyntheticEvent::FutureEvent { x: 1 };
                if writer.write(&welcome).await.is_err()
                    || writer.write(&future_event).await.is_err()
                    || writer.write(&ServerEvent::TabsChanged).await.is_err()
                {
                    break;
                }
            }
            ObservedClientHello::Rpc(ObservedRpc::OpenTab(open)) => {
                assert_eq!(open.host_files, Some(sample_host_files()));
                assert_eq!(
                    open.clipboard_host_file,
                    Some(PathBuf::from("/run/cb.json"))
                );
                assert_eq!(open.mcp_host_file, Some(PathBuf::from("/run/mcp.json")));
                assert_eq!(
                    open.agentd_host_file,
                    Some(PathBuf::from("/run/agentd.json"))
                );
                saw_generic_open_tab = true;
                if writer
                    .write(&RpcResponse::OpenedTab(sample_tab_meta_wire("tab-gen")))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            ObservedClientHello::Rpc(ObservedRpc::ListTabs {}) => {
                if writer.write(&RpcResponse::Tabs(Vec::new())).await.is_err() {
                    break;
                }
            }
            ObservedClientHello::SubscribeTab { tab_id } => {
                assert_eq!(tab_id, "tab-gen");
                let init = SubscribeTabInit::Ready {
                    snapshot: TermServerMessage::Exited { code: 0 },
                };
                let unknown_frame = FutureSyntheticStreamFrame::FutureFrame { seq: 1 };
                let copy = TabStreamOutbound::ClipboardCopy {
                    text: String::from("copied"),
                };
                if writer.write(&init).await.is_err()
                    || writer.write(&unknown_frame).await.is_err()
                    || writer.write(&copy).await.is_err()
                {
                    break;
                }
            }
        }
    }
    saw_generic_open_tab
}

#[tokio::test]
async fn client_handles_future_daemon_events_and_capability_gating() -> Result<(), Box<dyn Error>> {
    let dir = TempDataDir::new()?;
    let run_dir = RunDirectory::new(&dir.path());
    run_dir.create()?;
    let listener = UnixListener::bind(run_dir.socket_path())?;
    let server = tokio::spawn(serve_future_daemon(listener));

    let client = DaemonClient::connect_or_spawn(
        dir.path(),
        PathBuf::from("/nonexistent-daemon"),
        sample_toolchain_wire(),
    )
    .await?;
    assert!(client.supports(DaemonCapability::GenericHostFiles));
    assert!(client.supports(DaemonCapability::Unknown(String::from("future_mux_v2"))));
    assert!(!client.supports(DaemonCapability::TabScroll));

    let mut attachment = client.attach_server("srv-2").await?;
    assert!(
        attachment
            .capabilities
            .supports(&DaemonCapability::GenericHostFiles)
    );
    let update = attachment.events.next().await?;
    assert_eq!(update, AttachmentUpdate::Event(DaemonEvent::TabsChanged));

    let Some(size) = TerminalSize::new(80, 24) else {
        return Err("invalid test terminal size".into());
    };
    let meta = client
        .open_tab(
            TabId::new("tab-gen"),
            sample_launch_spec(),
            size,
            sample_host_files(),
        )
        .await?;
    assert_eq!(meta.id.as_str(), "tab-gen");

    assert!(matches!(
        client.scroll(&TabId::new("tab-gen"), 3).await,
        Err(DaemonClientError::UnsupportedCapability(
            DaemonCapability::TabScroll
        ))
    ));
    assert!(matches!(
        client.stop_vm("vm-1").await,
        Err(DaemonClientError::UnsupportedCapability(
            DaemonCapability::StopVm
        ))
    ));
    assert!(matches!(
        client
            .send_clipboard_request(
                &TabId::new("tab-gen"),
                String::from("r1"),
                ClipboardOp::Clear
            )
            .await,
        Err(DaemonClientError::UnsupportedCapability(
            DaemonCapability::ClipboardBridge
        ))
    ));
    let cmd_id = HostCommandId::new("cmd-1")?;
    assert!(matches!(
        client
            .resolve_host_command(&cmd_id, HostCommandDecision::Approve)
            .await,
        Err(DaemonClientError::UnsupportedCapability(
            DaemonCapability::HostCommands
        ))
    ));
    assert_eq!(
        client.list_tabs(None).await?,
        [] as [beamshift_core::terminal::TabMeta; 0]
    );

    let Some(mut sub) = client.subscribe_tab(&TabId::new("tab-gen")).await? else {
        return Err("expected tab subscription".into());
    };
    assert_eq!(
        sub.reader.next().await?,
        Some(TabStreamMessage::ClipboardCopy {
            text: String::from("copied"),
        })
    );

    assert!(server.await?);
    Ok(())
}

#[tokio::test]
async fn client_gates_tab_operations_when_tabs_capability_absent() -> Result<(), Box<dyn Error>> {
    let dir = TempDataDir::new()?;
    let run_dir = RunDirectory::new(&dir.path());
    run_dir.create()?;
    let listener = UnixListener::bind(run_dir.socket_path())?;

    let server = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return false;
        };
        let (read_half, write_half) = stream.into_split();
        let mut reader = FrameReader::new(read_half);
        let mut writer = FrameWriter::new(write_half);
        if let Ok(Some(ObservedClientHello::Rpc(ObservedRpc::Ping))) = reader.read().await {
            let reply = FuturePong::Pong {
                daemon_pid: 91,
                capabilities: Vec::new(),
                extra: 0,
            };
            return writer.write(&reply).await.is_ok();
        }
        false
    });

    let client = DaemonClient::connect_or_spawn(
        dir.path(),
        PathBuf::from("/nonexistent-daemon"),
        sample_toolchain_wire(),
    )
    .await?;
    assert_eq!(client.capabilities(), DaemonCapabilities::default());
    let tab_id = TabId::new("tab-1");
    let Some(size) = TerminalSize::new(80, 24) else {
        return Err("invalid test terminal size".into());
    };
    assert!(matches!(
        client.list_tabs(None).await,
        Err(DaemonClientError::UnsupportedCapability(
            DaemonCapability::Tabs
        ))
    ));
    assert!(matches!(
        client.get_tab(&tab_id).await,
        Err(DaemonClientError::UnsupportedCapability(
            DaemonCapability::Tabs
        ))
    ));
    assert!(matches!(
        client
            .open_tab(tab_id.clone(), sample_launch_spec(), size, Vec::new())
            .await,
        Err(DaemonClientError::UnsupportedCapability(
            DaemonCapability::Tabs
        ))
    ));
    assert!(matches!(
        client.close_tab(&tab_id).await,
        Err(DaemonClientError::UnsupportedCapability(
            DaemonCapability::Tabs
        ))
    ));
    assert!(matches!(
        client.write_input(&tab_id, b"hi").await,
        Err(DaemonClientError::UnsupportedCapability(
            DaemonCapability::Tabs
        ))
    ));
    assert!(matches!(
        client.resize(&tab_id, size).await,
        Err(DaemonClientError::UnsupportedCapability(
            DaemonCapability::Tabs
        ))
    ));
    assert!(matches!(
        client.subscribe_tab(&tab_id).await,
        Err(DaemonClientError::UnsupportedCapability(
            DaemonCapability::Tabs
        ))
    ));
    assert!(server.await?);
    Ok(())
}

#[tokio::test]
async fn client_refuses_host_command_when_daemon_lacks_host_command_capability()
-> Result<(), Box<dyn Error>> {
    use beamshift_contracts::HarnessId;
    use beamshift_core::terminal::{LaunchSpec, TabOwner};

    let dir = TempDataDir::new()?;
    let run_dir = RunDirectory::new(&dir.path());
    run_dir.create()?;
    let listener = UnixListener::bind(run_dir.socket_path())?;

    let server = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return false;
        };
        let (read_half, write_half) = stream.into_split();
        let mut reader = FrameReader::new(read_half);
        let mut writer = FrameWriter::new(write_half);
        if let Ok(Some(ObservedClientHello::Rpc(ObservedRpc::Ping))) = reader.read().await {
            let reply = FuturePong::Pong {
                daemon_pid: 92,
                capabilities: vec!["tabs"],
                extra: 0,
            };
            return writer.write(&reply).await.is_ok();
        }
        false
    });

    let client = DaemonClient::connect_or_spawn(
        dir.path(),
        PathBuf::from("/nonexistent-daemon"),
        sample_toolchain_wire(),
    )
    .await?;
    assert!(client.capabilities().supports(&DaemonCapability::Tabs));
    assert!(
        !client
            .capabilities()
            .supports(&DaemonCapability::HostCommand)
    );

    let Some(size) = TerminalSize::new(80, 24) else {
        return Err("invalid test terminal size".into());
    };
    let spec = LaunchSpec::HostCommand {
        owner: TabOwner::HostLogin {
            harness: HarnessId::parse("cc")?,
        },
        program: PathBuf::from("nix"),
        args: vec![String::from("run")],
        workdir: String::from("/tmp"),
        label: String::from("Claude Code login"),
    };
    let result = client
        .open_tab(TabId::new("host-login-1"), spec, size, Vec::new())
        .await;
    assert!(matches!(
        result,
        Err(DaemonClientError::UnsupportedCapability(
            DaemonCapability::HostCommand
        ))
    ));
    assert!(server.await?);
    Ok(())
}
