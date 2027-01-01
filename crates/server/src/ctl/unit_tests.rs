// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

use beamshift_contracts::{ComponentKind, ComponentVersions};
use beamshift_core::access::SEEDED_OWNER_ROLE_NAME;
use clap::Parser;

use crate::control::{
    AuthorizeResponse, ComponentRolloutReport, ComponentRolloutState, ControlClientError,
    ControlErrorWire, ControlExchangeStage, ServerStatus, TlsMode,
};

use super::format::{format_authorize_text, format_status_text};
use super::{Cli, Command, ControlTarget, CtlError, StatusArgs, StopArgs};

#[test]
fn cli_parses_authorize_defaults_and_flags() -> Result<(), Box<dyn Error>> {
    let defaults = Cli::try_parse_from(["beamshift-ctl", "authorize"])?;
    assert_eq!(defaults.data_dir, None);
    assert_eq!(defaults.socket, None);
    match defaults.command {
        Command::Authorize(args) => {
            assert_eq!(args.role, SEEDED_OWNER_ROLE_NAME);
            assert_eq!(args.label, None);
            assert_eq!(args.ttl_mins, None);
            assert!(!args.permanent);
            assert_eq!(args.url, None);
            assert!(!args.json);
        }
        other => return Err(format!("unexpected command: {other:?}").into()),
    }

    let full = Cli::try_parse_from([
        "beamshift-ctl",
        "--data-dir",
        "/var/lib/beamshift",
        "authorize",
        "--role",
        "reviewer",
        "--label",
        "Laptop",
        "--ttl-mins",
        "30",
        "--url",
        "https://beam.example/",
        "--json",
    ])?;
    assert_eq!(full.data_dir, Some(PathBuf::from("/var/lib/beamshift")));
    match full.command {
        Command::Authorize(args) => {
            assert_eq!(args.role, "reviewer");
            assert_eq!(args.label.as_deref(), Some("Laptop"));
            assert_eq!(args.ttl_mins, Some(30));
            assert!(!args.permanent);
            assert_eq!(args.url.as_deref(), Some("https://beam.example/"));
            assert!(args.json);
        }
        other => return Err(format!("unexpected command: {other:?}").into()),
    }

    let after_subcommand = Cli::try_parse_from([
        "beamshift-ctl",
        "status",
        "--data-dir",
        "/tmp/custom-data",
        "--json",
    ])?;
    assert_eq!(
        after_subcommand.data_dir,
        Some(PathBuf::from("/tmp/custom-data"))
    );
    assert!(matches!(
        after_subcommand.command,
        Command::Status(StatusArgs { json: true })
    ));

    let with_socket = Cli::try_parse_from(["beamshift-ctl", "stop", "--socket", "/tmp/ctrl.sock"])?;
    assert_eq!(with_socket.socket, Some(PathBuf::from("/tmp/ctrl.sock")));
    assert!(matches!(
        with_socket.command,
        Command::Stop(StopArgs { json: false })
    ));
    Ok(())
}

#[test]
fn cli_rejects_invalid_bounds_and_conflicting_flags() {
    assert!(Cli::try_parse_from(["beamshift-ctl", "authorize", "--ttl-mins", "0"]).is_err());
    assert!(Cli::try_parse_from(["beamshift-ctl", "authorize", "--ttl-mins", "-5"]).is_err());
    assert!(Cli::try_parse_from(["beamshift-ctl", "authorize", "--ttl-mins", "1441"]).is_err());
    assert!(
        Cli::try_parse_from([
            "beamshift-ctl",
            "authorize",
            "--permanent",
            "--ttl-mins",
            "10"
        ])
        .is_err()
    );
    assert!(Cli::try_parse_from(["beamshift-ctl", "authorize", "--url", "   "]).is_err());
    assert!(Cli::try_parse_from(["beamshift-ctl", "authorize", "--role", "  "]).is_err());
    assert!(
        Cli::try_parse_from([
            "beamshift-ctl",
            "--data-dir",
            "/tmp/a",
            "--socket",
            "/tmp/a.sock",
            "status"
        ])
        .is_err()
    );
    assert!(Cli::try_parse_from(["beamshift-ctl"]).is_err());
}

#[test]
fn formats_authorize_text_for_single_multi_permanent_and_notices() {
    let single_one_time = AuthorizeResponse {
        link_id: 1,
        role_id: 1,
        role_name: String::from("owner"),
        label: Some(String::from("Laptop")),
        single_use: true,
        expires_at: Some(1_700_000_060),
        ttl_mins: Some(1),
        token: String::from("tok-1"),
        base_urls: vec![String::from("http://127.0.0.1:8787")],
        redeem_urls: vec![String::from(
            "http://127.0.0.1:8787/auth/redeem?token=tok-1",
        )],
        notices: Vec::new(),
    };
    let single_out = format_authorize_text(&single_one_time);
    assert!(single_out.stderr.is_empty());
    assert_eq!(
        single_out.stdout,
        "Open this one-time link in your browser (role: owner, label: Laptop, expires in 1 minute):\nhttp://127.0.0.1:8787/auth/redeem?token=tok-1\n"
    );

    let multi_with_notice = AuthorizeResponse {
        link_id: 2,
        role_id: 1,
        role_name: String::from("owner"),
        label: None,
        single_use: true,
        expires_at: Some(1_700_000_900),
        ttl_mins: Some(15),
        token: String::from("tok-2"),
        base_urls: vec![
            String::from("https://box.tailnet.ts.net:8787"),
            String::from("https://127.0.0.1:8787"),
        ],
        redeem_urls: vec![
            String::from("https://box.tailnet.ts.net:8787/auth/redeem?token=tok-2"),
            String::from("https://127.0.0.1:8787/auth/redeem?token=tok-2"),
        ],
        notices: vec![String::from(
            "Tailscale HTTPS domain discovery failed: timed out",
        )],
    };
    let multi_out = format_authorize_text(&multi_with_notice);
    assert_eq!(
        multi_out.stderr,
        "beamshift-ctl: note: Tailscale HTTPS domain discovery failed: timed out\n"
    );
    assert!(multi_out.stdout.starts_with(
        "Open one of these one-time links in your browser (role: owner, expires in 15 minutes):\n"
    ));
    assert!(
        multi_out
            .stdout
            .contains("https://box.tailnet.ts.net:8787/auth/redeem?token=tok-2\n")
    );
    assert!(
        multi_out
            .stdout
            .contains("https://127.0.0.1:8787/auth/redeem?token=tok-2\n")
    );

    let permanent = AuthorizeResponse {
        link_id: 3,
        role_id: 2,
        role_name: String::from("reviewer"),
        label: Some(String::from("Phone")),
        single_use: false,
        expires_at: None,
        ttl_mins: None,
        token: String::from("tok-3"),
        base_urls: vec![String::from("https://beam.example")],
        redeem_urls: vec![String::from("https://beam.example/auth/redeem?token=tok-3")],
        notices: Vec::new(),
    };
    let perm_out = format_authorize_text(&permanent);
    assert_eq!(
        perm_out.stdout,
        "Open this reusable permanent link in your browser (role: reviewer, label: Phone):\nhttps://beam.example/auth/redeem?token=tok-3\n"
    );
}

#[test]
fn formats_status_text_with_urls_tls_and_component_hashes() {
    let status = ServerStatus {
        pid: 4242,
        version: String::from("0.1.0"),
        web_assets_hash: String::from("deadbeef1234"),
        components: ComponentVersions::new()
            .with_known(ComponentKind::WebAssets, "deadbeef1234")
            .with_known(ComponentKind::Server, "srv-abc123")
            .with_known(ComponentKind::Daemon, "dmn-new456")
            .with_known(ComponentKind::Agentd, "agd-7890ab"),
        executable_sha256: None,
        runtime_env_sha256: None,
        running_daemon_hash: Some(String::from("dmn-old111")),
        component_rollouts: Vec::new(),
        boot_id: String::from("boot-42"),
        started_at_ms: 1_700_000_000_000,
        bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8787),
        bound_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8787),
        vm_bridge_addr: None,
        tls_mode: TlsMode::Disabled,
        discovered_urls: vec![String::from("http://127.0.0.1:8787")],
        data_dir: PathBuf::from("/tmp/beamshift"),
        control_socket_path: PathBuf::from("/tmp/beamshift/run/control.sock"),
        log_path: PathBuf::from("/tmp/beamshift/run/server.log"),
    };
    let rendered = format_status_text(&status);
    assert!(rendered.contains("beamshift-server is running (pid 4242)"));
    assert!(rendered.contains("Health: ok"));
    assert!(rendered.contains("Version: 0.1.0"));
    assert!(rendered.contains("Web assets: deadbeef1234"));
    assert!(rendered.contains("Components:"));
    assert!(rendered.contains("    web_assets: deadbeef1234"));
    assert!(rendered.contains("    server: srv-abc123"));
    assert!(rendered.contains("    daemon: dmn-new456 (running: dmn-old111, update available)"));
    assert!(rendered.contains("Warning: terminal daemon build dmn-old1 differs from target"));
    assert!(rendered.contains("    agentd: agd-7890ab"));
    assert!(rendered.contains("Boot ID: boot-42"));
    assert!(rendered.contains("Started: 2023-11-14T22:13:20Z"));
    assert!(rendered.contains("Bound: 127.0.0.1:8787\n"));
    assert!(!rendered.contains("configured:"));
    assert!(!rendered.contains("VM bridge:"));
    assert!(rendered.contains("TLS: disabled"));
    assert!(rendered.contains("URL: http://127.0.0.1:8787"));
    assert!(rendered.contains("Data dir: /tmp/beamshift"));
    assert!(rendered.contains("Control socket: /tmp/beamshift/run/control.sock"));
    assert!(rendered.contains("Log file: /tmp/beamshift/run/server.log"));

    let mut deferred = status.clone();
    deferred.component_rollouts = vec![ComponentRolloutReport {
        component: String::from("daemon"),
        target_hash: Some(String::from("dmn-new456")),
        running_hash: Some(String::from("dmn-old111")),
        status: ComponentRolloutState::Deferred {
            running_hash: String::from("dmn-old111"),
            target_hash: String::from("dmn-new456"),
            active_sessions: 1,
        },
    }];
    let rendered_deferred = format_status_text(&deferred);
    assert!(rendered_deferred.contains("Warning: daemon rollout deferred (1 active session"));
    assert!(rendered_deferred.contains("Close active tabs or VMs"));

    let mut multi = status;
    multi.bind_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);
    multi.bound_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 8443);
    multi.vm_bridge_addr = Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 19_001));
    multi.tls_mode = TlsMode::Tailscale;
    multi.discovered_urls = vec![
        String::from("https://box.tailnet.ts.net:8443"),
        String::from("https://127.0.0.1:8443"),
    ];
    let rendered_multi = format_status_text(&multi);
    assert!(rendered_multi.contains("Bound: 0.0.0.0:8443 (configured: 0.0.0.0:0)"));
    assert!(rendered_multi.contains("VM bridge: 127.0.0.1:19001"));
    assert!(rendered_multi.contains("TLS: tailscale"));
    assert!(
        rendered_multi
            .contains("URLs:\n    https://box.tailnet.ts.net:8443\n    https://127.0.0.1:8443")
    );
}

#[test]
fn formats_actionable_errors_for_missing_stale_permission_and_server_errors() {
    let default_target = ControlTarget::DataDir {
        data_dir: PathBuf::from("/home/user/.local/share/beamshift"),
        explicit: false,
        socket_path: PathBuf::from("/home/user/.local/share/beamshift/run/control.sock"),
    };
    let not_found = CtlError::Control {
        target: default_target.clone(),
        source: ControlClientError::Connect {
            path: default_target.socket_path().to_path_buf(),
            source: io::Error::new(io::ErrorKind::NotFound, "no such file"),
        },
    };
    let msg = not_found.to_string();
    assert!(msg.contains(
        "beamshift-server is not running for data directory /home/user/.local/share/beamshift"
    ));
    assert!(msg.contains("not found"));
    assert!(msg.ends_with("Start it with: beamshift-server"));

    let explicit_target = ControlTarget::DataDir {
        data_dir: PathBuf::from("/tmp/custom"),
        explicit: true,
        socket_path: PathBuf::from("/tmp/custom/run/control.sock"),
    };
    let stale = CtlError::Control {
        target: explicit_target.clone(),
        source: ControlClientError::Connect {
            path: explicit_target.socket_path().to_path_buf(),
            source: io::Error::new(io::ErrorKind::ConnectionRefused, "refused"),
        },
    };
    let stale_msg = stale.to_string();
    assert!(
        stale_msg.contains("stale control socket /tmp/custom/run/control.sock refused connection")
    );
    assert!(stale_msg.ends_with("Start it with: beamshift-server --data-dir /tmp/custom"));

    let socket_target = ControlTarget::Socket {
        socket_path: PathBuf::from("/run/custom.sock"),
    };
    let socket_absent = CtlError::Control {
        target: socket_target,
        source: ControlClientError::Connect {
            path: PathBuf::from("/run/custom.sock"),
            source: io::Error::new(io::ErrorKind::NotFound, "missing"),
        },
    };
    assert!(socket_absent.to_string().contains("--socket"));

    let perm_denied = CtlError::Control {
        target: explicit_target.clone(),
        source: ControlClientError::Connect {
            path: explicit_target.socket_path().to_path_buf(),
            source: io::Error::new(io::ErrorKind::PermissionDenied, "permission denied"),
        },
    };
    assert!(perm_denied.to_string().contains("permissions"));

    let timed_out = CtlError::Control {
        target: explicit_target.clone(),
        source: ControlClientError::TimedOut {
            stage: ControlExchangeStage::AwaitReply,
            limit: Duration::from_secs(10),
        },
    };
    assert!(timed_out.to_string().contains("10000 ms"));

    let missing_role = CtlError::Control {
        target: explicit_target.clone(),
        source: ControlClientError::Server(ControlErrorWire::RoleNotFound {
            role: String::from("ghost"),
        }),
    };
    assert!(
        missing_role
            .to_string()
            .contains("role 'ghost' was not found")
    );
    assert!(missing_role.to_string().contains("default: owner"));

    let shutting_down = CtlError::Control {
        target: explicit_target,
        source: ControlClientError::Server(ControlErrorWire::ShuttingDown),
    };
    assert!(shutting_down.to_string().contains("already shutting down"));
    assert!(
        shutting_down
            .to_string()
            .contains("beamshift-server --data-dir /tmp/custom")
    );
}
