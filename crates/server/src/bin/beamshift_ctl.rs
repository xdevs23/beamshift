// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

use std::env;
use std::error::Error;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use beamshift_contracts::{ComponentKind, ComponentUpdateDecision, compare_component_hash};
use beamshift_core::access::SEEDED_OWNER_ROLE_NAME;
use beamshift_daemon_protocol::run_dir::default_data_dir;
use beamshift_server::access_links::{MAX_TTL_MINS, MIN_TTL_MINS};
use beamshift_server::control::{
    AuthorizeRequest, AuthorizeResponse, ComponentRolloutState, ControlClient, ControlClientError,
    ControlErrorWire, ServerStatus, TlsMode, control_socket_path,
};
use clap::{Args, Parser, Subcommand};
use serde::Serialize;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

const URL_ENV_VAR: &str = "BEAMSHIFT_URL";

#[derive(Debug, Parser)]
#[command(name = "beamshift-ctl", version)]
struct Cli {
    #[arg(long, global = true, conflicts_with = "socket")]
    data_dir: Option<PathBuf>,
    #[arg(long, global = true, conflicts_with = "data_dir")]
    socket: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    Authorize(AuthorizeArgs),
    Stop(StopArgs),
    Status(StatusArgs),
}

#[derive(Debug, Args)]
struct AuthorizeArgs {
    #[arg(long, default_value = SEEDED_OWNER_ROLE_NAME, value_parser = parse_non_empty_role)]
    role: String,
    #[arg(long)]
    label: Option<String>,
    #[arg(
        long,
        conflicts_with = "permanent",
        value_parser = clap::value_parser!(i64).range(MIN_TTL_MINS..=MAX_TTL_MINS)
    )]
    ttl_mins: Option<i64>,
    #[arg(long, conflicts_with = "ttl_mins")]
    permanent: bool,
    #[arg(long, value_parser = parse_non_empty_url)]
    url: Option<String>,
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct StopArgs {
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct StatusArgs {
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ControlTarget {
    DataDir {
        data_dir: PathBuf,
        explicit: bool,
        socket_path: PathBuf,
    },
    Socket {
        socket_path: PathBuf,
    },
}

impl ControlTarget {
    fn resolve(data_dir: Option<PathBuf>, socket: Option<PathBuf>) -> Self {
        if let Some(socket_path) = socket {
            return Self::Socket { socket_path };
        }
        let (data_dir, explicit) = match data_dir {
            Some(path) => (path, true),
            None => (default_data_dir(), false),
        };
        let socket_path = control_socket_path(&data_dir);
        Self::DataDir {
            data_dir,
            explicit,
            socket_path,
        }
    }

    fn socket_path(&self) -> &Path {
        match self {
            Self::DataDir { socket_path, .. } | Self::Socket { socket_path } => socket_path,
        }
    }

    fn client(&self) -> ControlClient {
        ControlClient::new(self.socket_path().to_path_buf())
    }

    fn start_command(&self) -> String {
        match self {
            Self::DataDir {
                data_dir,
                explicit: true,
                ..
            } => format!("beamshift-server --data-dir {}", data_dir.display()),
            Self::DataDir {
                explicit: false, ..
            }
            | Self::Socket { .. } => String::from("beamshift-server"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CommandOutput {
    stdout: String,
    stderr: String,
}

#[derive(Debug, Serialize, serde::Deserialize, PartialEq, Eq)]
struct StopOutput {
    status: String,
}

#[derive(Debug)]
enum CtlError {
    Control {
        target: ControlTarget,
        source: ControlClientError,
    },
    EncodeJson(serde_json::Error),
}

impl fmt::Display for CtlError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Control { target, source } => format_control_error(formatter, target, source),
            Self::EncodeJson(err) => write!(formatter, "failed to encode JSON output: {err}"),
        }
    }
}

impl Error for CtlError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Control { source, .. } => Some(source),
            Self::EncodeJson(source) => Some(source),
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let env_url = env_non_empty(URL_ENV_VAR);
    match execute(cli, env_url.as_deref()).await {
        Ok(output) => {
            if !output.stderr.is_empty() {
                eprint!("{}", output.stderr);
            }
            print!("{}", output.stdout);
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("beamshift-ctl: {err}");
            ExitCode::FAILURE
        }
    }
}

async fn execute(cli: Cli, env_url: Option<&str>) -> Result<CommandOutput, CtlError> {
    let target = ControlTarget::resolve(cli.data_dir, cli.socket);
    let client = target.client();
    match cli.command {
        Command::Authorize(args) => {
            let url_override = args.url.or_else(|| {
                env_url
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(ToOwned::to_owned)
            });
            let response = client
                .authorize(AuthorizeRequest {
                    role: args.role,
                    label: args.label,
                    ttl_mins: args.ttl_mins,
                    permanent: args.permanent,
                    url_override,
                })
                .await
                .map_err(|source| CtlError::Control {
                    target: target.clone(),
                    source,
                })?;
            if args.json {
                Ok(CommandOutput {
                    stdout: format_json(&response)?,
                    stderr: String::new(),
                })
            } else {
                Ok(format_authorize_text(&response))
            }
        }
        Command::Stop(args) => {
            client.stop().await.map_err(|source| CtlError::Control {
                target: target.clone(),
                source,
            })?;
            let stdout = if args.json {
                format_json(&StopOutput {
                    status: String::from("stopping"),
                })?
            } else {
                String::from("beamshift-server is stopping.\n")
            };
            Ok(CommandOutput {
                stdout,
                stderr: String::new(),
            })
        }
        Command::Status(args) => {
            let status = client.status().await.map_err(|source| CtlError::Control {
                target: target.clone(),
                source,
            })?;
            let stdout = if args.json {
                format_json(&status)?
            } else {
                format_status_text(&status)
            };
            Ok(CommandOutput {
                stdout,
                stderr: String::new(),
            })
        }
    }
}

fn format_control_error(
    formatter: &mut fmt::Formatter<'_>,
    target: &ControlTarget,
    source: &ControlClientError,
) -> fmt::Result {
    if source.is_server_absent() {
        let reason = match source {
            ControlClientError::Connect { path, source: io }
                if io.kind() == io::ErrorKind::ConnectionRefused =>
            {
                format!("stale control socket {} refused connection", path.display())
            }
            ControlClientError::Connect { path, .. } => {
                format!("control socket {} not found", path.display())
            }
            _ => format!(
                "control socket {} unavailable",
                target.socket_path().display()
            ),
        };
        return match target {
            ControlTarget::DataDir { data_dir, .. } => write!(
                formatter,
                "beamshift-server is not running for data directory {} ({reason}). Start it with: {}",
                data_dir.display(),
                target.start_command()
            ),
            ControlTarget::Socket { socket_path } => write!(
                formatter,
                "beamshift-server is not running at control socket {} ({reason}). Start beamshift-server or check --socket.",
                socket_path.display()
            ),
        };
    }

    match source {
        ControlClientError::Connect { path, source: io } => write!(
            formatter,
            "cannot connect to beamshift-server control socket {}: {io}. Verify beamshift-server is running under your user account and that the socket permissions allow access.",
            path.display()
        ),
        ControlClientError::TimedOut { .. } => write!(
            formatter,
            "{source} ({}). Check the beamshift-server log or restart the server.",
            target.socket_path().display()
        ),
        ControlClientError::ClosedWithoutReply
        | ControlClientError::Frame { .. }
        | ControlClientError::UnexpectedReply { .. } => write!(
            formatter,
            "{source}. Check the beamshift-server log and verify beamshift-ctl matches the running server version."
        ),
        ControlClientError::Server(wire) => format_server_error(formatter, target, wire),
    }
}

fn format_server_error(
    formatter: &mut fmt::Formatter<'_>,
    target: &ControlTarget,
    wire: &ControlErrorWire,
) -> fmt::Result {
    match wire {
        ControlErrorWire::RoleNotFound { role } => write!(
            formatter,
            "role '{role}' was not found. Pass an existing role name or numeric role ID (default: {SEEDED_OWNER_ROLE_NAME})."
        ),
        ControlErrorWire::InvalidTtlMinutes { ttl_mins } => write!(
            formatter,
            "--ttl-mins must be between {MIN_TTL_MINS} and {MAX_TTL_MINS}, got {ttl_mins}."
        ),
        ControlErrorWire::ConflictingLifetime => formatter
            .write_str("cannot combine --permanent with --ttl-mins. Choose one lifetime option."),
        ControlErrorWire::ShuttingDown => write!(
            formatter,
            "beamshift-server is already shutting down. Wait for it to exit, then start it with: {}",
            target.start_command()
        ),
        ControlErrorWire::InvalidRequest { .. } => write!(
            formatter,
            "{wire}. Verify beamshift-ctl matches the running beamshift-server version."
        ),
        ControlErrorWire::Internal { .. } => {
            write!(
                formatter,
                "{wire}. Check the beamshift-server log for details."
            )
        }
        ControlErrorWire::InvalidBinaryPath { .. }
        | ControlErrorWire::HandoffInProgress
        | ControlErrorWire::HandoffFailed { .. }
        | ControlErrorWire::NotImplemented { .. } => {
            write!(formatter, "{wire}.")
        }
    }
}

fn format_authorize_header(response: &AuthorizeResponse) -> String {
    let mut details = vec![format!("role: {}", response.role_name)];
    if let Some(label) = response.label.as_deref() {
        details.push(format!("label: {label}"));
    }
    if let Some(minutes) = response.ttl_mins {
        let unit = if minutes == 1 { "minute" } else { "minutes" };
        details.push(format!("expires in {minutes} {unit}"));
    }
    let lead = match (response.single_use, response.redeem_urls.len() > 1) {
        (false, false) => "Open this reusable permanent link in your browser",
        (false, true) => "Open one of these reusable permanent links in your browser",
        (true, false) => "Open this one-time link in your browser",
        (true, true) => "Open one of these one-time links in your browser",
    };
    format!("{lead} ({}):", details.join(", "))
}

fn format_authorize_text(response: &AuthorizeResponse) -> CommandOutput {
    let stderr = if response.notices.is_empty() {
        String::new()
    } else {
        let lines: Vec<String> = response
            .notices
            .iter()
            .map(|notice| format!("beamshift-ctl: note: {notice}"))
            .collect();
        let mut text = lines.join("\n");
        text.push('\n');
        text
    };
    let mut lines = Vec::with_capacity(response.redeem_urls.len() + 1);
    lines.push(format_authorize_header(response));
    lines.extend(response.redeem_urls.iter().cloned());
    let mut stdout = lines.join("\n");
    stdout.push('\n');
    CommandOutput { stdout, stderr }
}

fn format_status_text(status: &ServerStatus) -> String {
    let mut lines = vec![
        format!("beamshift-server is running (pid {})", status.pid),
        String::from("  Health: ok"),
        format!("  Version: {}", status.version),
        format!("  Web assets: {}", status.web_assets_hash),
    ];
    if !status.components.is_empty() {
        lines.push(String::from("  Components:"));
        for (name, hash) in status.components.iter() {
            if name == ComponentKind::Daemon.as_str()
                && let Some(running) = status.running_daemon_hash.as_deref()
            {
                match compare_component_hash(Some(running), Some(hash)) {
                    ComponentUpdateDecision::UpdateRequired => {
                        lines.push(format!(
                            "    {name}: {hash} (running: {running}, update available)"
                        ));
                    }
                    ComponentUpdateDecision::Unchanged | ComponentUpdateDecision::Missing => {
                        lines.push(format!("    {name}: {hash}"));
                    }
                }
            } else {
                lines.push(format!("    {name}: {hash}"));
            }
        }
    }
    if status.components.get_known(ComponentKind::Daemon).is_none()
        && let Some(running) = status.running_daemon_hash.as_deref()
    {
        lines.push(format!("  Running daemon: {running}"));
    }
    append_component_rollout_lines(&mut lines, &status.component_rollouts);
    lines.push(format!("  Boot ID: {}", status.boot_id));
    lines.push(format!(
        "  Started: {}",
        format_started_at(status.started_at_ms)
    ));
    if status.bind_addr == status.bound_addr {
        lines.push(format!("  Bound: {}", status.bound_addr));
    } else {
        lines.push(format!(
            "  Bound: {} (configured: {})",
            status.bound_addr, status.bind_addr
        ));
    }
    if let Some(vm_bridge_addr) = status.vm_bridge_addr {
        lines.push(format!("  VM bridge: {vm_bridge_addr}"));
    }
    lines.push(format!("  TLS: {}", format_tls_mode(status.tls_mode)));
    match status.discovered_urls.as_slice() {
        [single] => lines.push(format!("  URL: {single}")),
        many if !many.is_empty() => {
            lines.push(String::from("  URLs:"));
            for url in many {
                lines.push(format!("    {url}"));
            }
        }
        _ => {}
    }
    lines.push(format!("  Data dir: {}", status.data_dir.display()));
    lines.push(format!(
        "  Control socket: {}",
        status.control_socket_path.display()
    ));
    lines.push(format!("  Log file: {}", status.log_path.display()));
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

fn append_component_rollout_lines(
    lines: &mut Vec<String>,
    rollouts: &[beamshift_server::control::ComponentRolloutReport],
) {
    for rollout in rollouts {
        match &rollout.status {
            ComponentRolloutState::Unsupported { .. } => {
                lines.push(format!(
                    "  Rollout ({}): unsupported by running daemon",
                    rollout.component
                ));
            }
            ComponentRolloutState::Deferred {
                active_sessions, ..
            } => lines.push(format!(
                "  Rollout ({}): deferred ({active_sessions} active session(s))",
                rollout.component
            )),
            ComponentRolloutState::Applying { .. } => {
                lines.push(format!("  Rollout ({}): applying", rollout.component));
            }
            ComponentRolloutState::BackedOff {
                attempts,
                exhausted,
                ..
            } => {
                let suffix = if *exhausted {
                    "exhausted"
                } else {
                    "backing off"
                };
                lines.push(format!(
                    "  Rollout ({}): {suffix} after {attempts} attempt(s)",
                    rollout.component
                ));
            }
            ComponentRolloutState::UpToDate | ComponentRolloutState::MissingHash => {}
        }
    }
}

const fn format_tls_mode(mode: TlsMode) -> &'static str {
    match mode {
        TlsMode::Disabled => "disabled",
        TlsMode::SelfSigned => "self-signed",
        TlsMode::Tailscale => "tailscale",
    }
}

fn format_started_at(started_at_ms: i64) -> String {
    let nanos = time::Duration::milliseconds(started_at_ms).whole_nanoseconds();
    OffsetDateTime::from_unix_timestamp_nanos(nanos)
        .ok()
        .and_then(|timestamp| timestamp.format(&Rfc3339).ok())
        .unwrap_or_else(|| format!("{started_at_ms} ms"))
}

fn format_json<T: Serialize>(value: &T) -> Result<String, CtlError> {
    let mut encoded = serde_json::to_string_pretty(value).map_err(CtlError::EncodeJson)?;
    encoded.push('\n');
    Ok(encoded)
}

fn parse_non_empty_url(value: &str) -> Result<String, &'static str> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err("URL must not be empty");
    }
    Ok(trimmed.to_owned())
}

fn parse_non_empty_role(value: &str) -> Result<String, &'static str> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err("role must not be empty");
    }
    Ok(trimmed.to_owned())
}

fn env_non_empty(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fs;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::process;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use beamshift_contracts::{ComponentKind, ComponentVersions};
    use beamshift_core::access::AccessStore;
    use beamshift_server::control::{
        ControlExchangeStage, ControlListenerHandoff, ControlRuntime, ControlRuntimeConfig,
        ControlServer, ServerLock, ServerRunDirectory,
    };
    use beamshift_store::SqliteStore;
    use tokio::net::UnixListener;
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    use super::*;

    struct TempDataDir {
        path: PathBuf,
    }

    impl TempDataDir {
        fn new(label: &str) -> Result<Self, Box<dyn Error>> {
            let path = env::temp_dir().join(format!("beamshift-ctl-{label}-{}", Uuid::new_v4()));
            fs::create_dir_all(&path)?;
            Ok(Self { path })
        }
    }

    impl Drop for TempDataDir {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.path)
                && err.kind() != io::ErrorKind::NotFound
            {
                eprintln!("cleanup failed for {}: {err}", self.path.display());
            }
        }
    }

    struct LiveControlFixture {
        temp: TempDataDir,
        run_dir: ServerRunDirectory,
        store: Arc<SqliteStore>,
        shutdown: CancellationToken,
        on_stop_called: Arc<AtomicBool>,
        server_task: tokio::task::JoinHandle<()>,
        control_handoff: ControlListenerHandoff,
        _lock: ServerLock,
    }

    impl LiveControlFixture {
        fn start(label: &str, tls_enabled: bool) -> Result<Self, Box<dyn Error>> {
            let temp = TempDataDir::new(label)?;
            let run_dir = ServerRunDirectory::new(&temp.path);
            let lock = ServerLock::acquire(&run_dir)?;
            let socket = lock.bind_control_socket()?;
            let store = Arc::new(SqliteStore::open(&temp.path)?);
            let shutdown = CancellationToken::new();
            let on_stop_called = Arc::new(AtomicBool::new(false));
            let stop_flag = Arc::clone(&on_stop_called);
            let runtime = Arc::new(ControlRuntime::new(ControlRuntimeConfig {
                pid: process::id(),
                version: String::from("0.1.0-ctl-test"),
                web_assets_hash: String::from("abcdef0123456789"),
                components: ComponentVersions::new()
                    .with_known(ComponentKind::WebAssets, "abcdef0123456789")
                    .with_known(ComponentKind::Server, "srv-ctl-hash")
                    .with_known(ComponentKind::Daemon, "dmn-ctl-hash")
                    .with_known(ComponentKind::Agentd, "agd-ctl-hash"),
                executable_sha256: None,
                runtime_env_sha256: None,
                running_daemon_hash: Some(Arc::new(|| Some(String::from("dmn-ctl-hash")))),
                component_rollouts: None,
                boot_id: String::from("boot-ctl-1"),
                started_at_ms: 1_700_000_000_000,
                bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
                bound_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 18_787),
                vm_bridge_addr: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 19_001)),
                tls_enabled,
                tailscale_socket: temp.path.join("missing-tailscaled.sock"),
                data_dir: temp.path.clone(),
                control_socket_path: run_dir.control_socket_path(),
                log_path: run_dir.log_path(),
                store: Arc::clone(&store),
                shutdown: shutdown.clone(),
                on_stop: Some(Arc::new(move || {
                    stop_flag.store(true, Ordering::SeqCst);
                })),
                handoff_handler: None,
            }));
            let (control_handoff, control_handoff_rx) = ControlListenerHandoff::pair();
            let server_task =
                ControlServer::spawn_with_handoff(socket, runtime, control_handoff_rx);
            Ok(Self {
                temp,
                run_dir,
                store,
                shutdown,
                on_stop_called,
                server_task,
                control_handoff,
                _lock: lock,
            })
        }

        async fn finish(self) -> Result<(), Box<dyn Error>> {
            self.shutdown.cancel();
            self.server_task.await?;
            drop(self.control_handoff);
            Ok(())
        }
    }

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

        let with_socket =
            Cli::try_parse_from(["beamshift-ctl", "stop", "--socket", "/tmp/ctrl.sock"])?;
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
        assert!(
            multi_out
                .stdout
                .starts_with("Open one of these one-time links in your browser (role: owner, expires in 15 minutes):\n")
        );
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
        assert!(
            rendered.contains("    daemon: dmn-new456 (running: dmn-old111, update available)")
        );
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
            stale_msg
                .contains("stale control socket /tmp/custom/run/control.sock refused connection")
        );
        assert!(stale_msg.ends_with("Start it with: beamshift-server --data-dir /tmp/custom"));

        let socket_target = ControlTarget::Socket {
            socket_path: PathBuf::from("/run/custom.sock"),
        };
        let socket_absent = CtlError::Control {
            target: socket_target.clone(),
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

    #[tokio::test]
    async fn end_to_end_status_and_stop_over_control_socket() -> Result<(), Box<dyn Error>> {
        let fixture = LiveControlFixture::start("e2e-status", false)?;
        let data_dir_arg = fixture.temp.path.to_string_lossy().into_owned();

        let status_out = execute(
            Cli::try_parse_from(["beamshift-ctl", "--data-dir", &data_dir_arg, "status"])?,
            None,
        )
        .await?;
        assert!(status_out.stderr.is_empty());
        assert!(
            status_out
                .stdout
                .contains(&format!("pid {}", process::id()))
        );
        assert!(status_out.stdout.contains("Version: 0.1.0-ctl-test"));
        assert!(status_out.stdout.contains("Web assets: abcdef0123456789"));
        assert!(status_out.stdout.contains("Components:"));
        assert!(status_out.stdout.contains("    server: srv-ctl-hash"));
        assert!(status_out.stdout.contains("    daemon: dmn-ctl-hash\n"));
        assert!(status_out.stdout.contains("    agentd: agd-ctl-hash"));
        assert!(
            status_out
                .stdout
                .contains("Bound: 127.0.0.1:18787 (configured: 127.0.0.1:0)")
        );
        assert!(status_out.stdout.contains("VM bridge: 127.0.0.1:19001"));
        assert!(status_out.stdout.contains("TLS: disabled"));
        assert!(status_out.stdout.contains("URL: http://127.0.0.1:18787"));

        let status_json = execute(
            Cli::try_parse_from([
                "beamshift-ctl",
                "status",
                "--data-dir",
                &data_dir_arg,
                "--json",
            ])?,
            None,
        )
        .await?;
        let parsed_status: ServerStatus = serde_json::from_str(&status_json.stdout)?;
        assert_eq!(parsed_status.pid, process::id());
        assert_eq!(parsed_status.web_assets_hash, "abcdef0123456789");
        assert_eq!(
            parsed_status.components.get_known(ComponentKind::Server),
            Some("srv-ctl-hash")
        );
        assert_eq!(
            parsed_status.components.get_known(ComponentKind::Daemon),
            Some("dmn-ctl-hash")
        );
        assert_eq!(
            parsed_status.running_daemon_hash.as_deref(),
            Some("dmn-ctl-hash")
        );

        let stop_out = execute(
            Cli::try_parse_from(["beamshift-ctl", "--data-dir", &data_dir_arg, "stop"])?,
            None,
        )
        .await?;
        assert_eq!(stop_out.stdout, "beamshift-server is stopping.\n");
        assert!(fixture.on_stop_called.load(Ordering::SeqCst));
        assert!(fixture.shutdown.is_cancelled());
        fixture.server_task.await?;

        let after_stop = execute(
            Cli::try_parse_from(["beamshift-ctl", "--data-dir", &data_dir_arg, "status"])?,
            None,
        )
        .await;
        match after_stop {
            Err(err) => {
                let text = err.to_string();
                assert!(text.contains("beamshift-server is not running"));
                assert!(text.contains(&format!("beamshift-server --data-dir {data_dir_arg}")));
            }
            Ok(other) => return Err(format!("expected not-running error, got {other:?}").into()),
        }

        let json_fixture = LiveControlFixture::start("e2e-stop-json", false)?;
        let json_dir = json_fixture.temp.path.to_string_lossy().into_owned();
        let stop_json = execute(
            Cli::try_parse_from(["beamshift-ctl", "--data-dir", &json_dir, "stop", "--json"])?,
            None,
        )
        .await?;
        let parsed_stop: StopOutput = serde_json::from_str(&stop_json.stdout)?;
        assert_eq!(parsed_stop.status, "stopping");
        json_fixture.server_task.await?;
        Ok(())
    }

    #[tokio::test]
    async fn end_to_end_authorize_over_control_socket() -> Result<(), Box<dyn Error>> {
        let fixture = LiveControlFixture::start("e2e-auth", false)?;
        let data_dir_arg = fixture.temp.path.to_string_lossy().into_owned();

        let auth_out = execute(
            Cli::try_parse_from([
                "beamshift-ctl",
                "--data-dir",
                &data_dir_arg,
                "authorize",
                "--label",
                "Workstation",
                "--ttl-mins",
                "20",
            ])?,
            None,
        )
        .await?;
        assert!(auth_out.stderr.is_empty());
        assert!(
            auth_out
                .stdout
                .contains("Open this one-time link in your browser (role: owner, label: Workstation, expires in 20 minutes):")
        );
        assert!(
            auth_out
                .stdout
                .contains("http://127.0.0.1:18787/auth/redeem?token=")
        );

        let unknown_role_err = execute(
            Cli::try_parse_from([
                "beamshift-ctl",
                "--data-dir",
                &data_dir_arg,
                "authorize",
                "--role",
                "does-not-exist",
            ])?,
            None,
        )
        .await;
        match unknown_role_err {
            Err(err) => assert!(
                err.to_string()
                    .contains("role 'does-not-exist' was not found")
            ),
            Ok(other) => return Err(format!("expected unknown role error, got {other:?}").into()),
        }

        fixture.finish().await?;
        Ok(())
    }

    #[tokio::test]
    async fn end_to_end_authorize_url_overrides_and_socket_flag() -> Result<(), Box<dyn Error>> {
        let fixture = LiveControlFixture::start("e2e-auth-url", false)?;
        let reviewer = fixture.store.create_role("reviewer")?;
        let data_dir_arg = fixture.temp.path.to_string_lossy().into_owned();
        let socket_path = fixture.run_dir.control_socket_path();
        let socket_arg = socket_path.to_string_lossy();

        let auth_env_override = execute(
            Cli::try_parse_from([
                "beamshift-ctl",
                "--data-dir",
                &data_dir_arg,
                "authorize",
                "--role",
                &reviewer.id.as_i64().to_string(),
                "--permanent",
                "--json",
            ])?,
            Some("https://env.beam.example/"),
        )
        .await?;
        let parsed_auth: AuthorizeResponse = serde_json::from_str(&auth_env_override.stdout)?;
        assert_eq!(parsed_auth.role_id, reviewer.id.as_i64());
        assert_eq!(parsed_auth.role_name, "reviewer");
        assert!(!parsed_auth.single_use);
        assert_eq!(parsed_auth.ttl_mins, None);
        assert_eq!(
            parsed_auth.base_urls,
            vec![String::from("https://env.beam.example")]
        );
        assert_eq!(
            parsed_auth.redeem_urls,
            vec![format!(
                "https://env.beam.example/auth/redeem?token={}",
                parsed_auth.token
            )]
        );

        let auth_flag_wins = execute(
            Cli::try_parse_from([
                "beamshift-ctl",
                "--socket",
                socket_arg.as_ref(),
                "authorize",
                "--url",
                "https://flag.beam.example/",
                "--json",
            ])?,
            Some("https://env.beam.example/"),
        )
        .await?;
        let parsed_flag_auth: AuthorizeResponse = serde_json::from_str(&auth_flag_wins.stdout)?;
        assert_eq!(
            parsed_flag_auth.base_urls,
            vec![String::from("https://flag.beam.example")]
        );

        let stored_links = fixture.store.list_access_links()?;
        assert!(
            stored_links
                .iter()
                .any(|link| link.id.as_i64() == parsed_auth.link_id)
        );
        assert!(
            stored_links
                .iter()
                .any(|link| link.id.as_i64() == parsed_flag_auth.link_id)
        );

        fixture.finish().await?;
        Ok(())
    }

    #[tokio::test]
    async fn end_to_end_tls_authorize_surfaces_discovery_notices_and_stale_socket_error()
    -> Result<(), Box<dyn Error>> {
        let fixture = LiveControlFixture::start("e2e-tls", true)?;
        let data_dir_arg = fixture.temp.path.to_string_lossy().into_owned();

        let auth_out = execute(
            Cli::try_parse_from(["beamshift-ctl", "--data-dir", &data_dir_arg, "authorize"])?,
            None,
        )
        .await?;
        assert!(
            auth_out
                .stderr
                .contains("beamshift-ctl: note: Tailscale HTTPS domain discovery failed:")
        );
        assert!(
            auth_out
                .stdout
                .contains("https://127.0.0.1:18787/auth/redeem?token=")
        );

        fixture.finish().await?;

        let stale_temp = TempDataDir::new("stale-sock")?;
        let stale_run_dir = ServerRunDirectory::new(&stale_temp.path);
        stale_run_dir.create()?;
        let stale_socket_path = stale_run_dir.control_socket_path();
        let listener = UnixListener::bind(&stale_socket_path)?;
        drop(listener);
        assert!(stale_socket_path.exists());

        let stale_data_dir_arg = stale_temp.path.to_string_lossy().into_owned();
        let stale_err = execute(
            Cli::try_parse_from(["beamshift-ctl", "--data-dir", &stale_data_dir_arg, "status"])?,
            None,
        )
        .await;
        match stale_err {
            Err(err) => {
                let text = err.to_string();
                assert!(text.contains("beamshift-server is not running"));
                assert!(text.contains("stale control socket"));
                assert!(
                    text.contains(&format!("beamshift-server --data-dir {stale_data_dir_arg}"))
                );
            }
            Ok(other) => return Err(format!("expected stale socket error, got {other:?}").into()),
        }
        Ok(())
    }
}
