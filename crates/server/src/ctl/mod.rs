// SPDX-License-Identifier: AGPL-3.0-only

mod format;
#[cfg(test)]
mod live_tests;
#[cfg(test)]
mod unit_tests;

use std::env;
use std::error::Error;
use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use beamshift_core::access::SEEDED_OWNER_ROLE_NAME;
use beamshift_daemon_protocol::run_dir::default_data_dir;
use clap::{Args, Parser, Subcommand};
use serde::{Deserialize, Serialize};

use crate::access_links::{MAX_TTL_MINS, MIN_TTL_MINS};
use crate::control::{
    AuthorizeRequest, ControlClient, ControlClientError, ControlErrorWire, control_socket_path,
};

use format::{format_authorize_text, format_json, format_status_text};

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

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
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

#[must_use]
pub fn run_from_args<I, T>(args: I) -> ExitCode
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let cli = Cli::parse_from(args);
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("beamshift-ctl: failed to initialize async runtime: {err}");
            return ExitCode::FAILURE;
        }
    };
    let env_url = env_non_empty(URL_ENV_VAR);
    match runtime.block_on(execute(cli, env_url.as_deref())) {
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
        ControlErrorWire::Internal { .. } => write!(
            formatter,
            "{wire}. Check the beamshift-server log for details."
        ),
        ControlErrorWire::InvalidBinaryPath { .. }
        | ControlErrorWire::HandoffInProgress
        | ControlErrorWire::HandoffFailed { .. }
        | ControlErrorWire::NotImplemented { .. } => write!(formatter, "{wire}."),
    }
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
