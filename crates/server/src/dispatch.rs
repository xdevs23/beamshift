// SPDX-License-Identifier: AGPL-3.0-only

use std::env;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};

use beamshift_daemon_protocol::client::DaemonCommand;

use crate::git_prompt;

pub(crate) const INTERNAL_DAEMON_ARG: &str = "--internal-daemon";
const CTL_BIN_NAME: &str = "beamshift-ctl";
const DAEMON_BIN_NAME: &str = "beamshift-daemon";
const CTL_SUBCOMMAND: &str = "ctl";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HostDispatch {
    GitAskpass,
    Ctl(Vec<OsString>),
    Daemon(Vec<OsString>),
    Server,
}

pub(crate) fn resolve_daemon_command(explicit: Option<PathBuf>) -> io::Result<DaemonCommand> {
    if let Some(program) = explicit {
        return Ok(DaemonCommand::from(program));
    }
    let program = env::current_exe()?;
    Ok(DaemonCommand::with_args(
        program,
        vec![OsString::from(INTERNAL_DAEMON_ARG)],
    ))
}

#[must_use]
pub(crate) fn classify_invocation(args: &[OsString]) -> HostDispatch {
    if let Some(arg0) = args.first() {
        if git_prompt::is_askpass_arg0(arg0.as_os_str()) {
            return HostDispatch::GitAskpass;
        }
        if let Some(file_name) = Path::new(arg0).file_name() {
            if file_name == OsStr::new(CTL_BIN_NAME) {
                return HostDispatch::Ctl(args.to_vec());
            }
            if file_name == OsStr::new(DAEMON_BIN_NAME) {
                let mut forwarded = Vec::with_capacity(args.len());
                forwarded.push(OsString::from(DAEMON_BIN_NAME));
                let rest = match args.get(1) {
                    Some(first) if first == OsStr::new(INTERNAL_DAEMON_ARG) => &args[2..],
                    _ => args.get(1..).unwrap_or(&[]),
                };
                forwarded.extend(rest.iter().cloned());
                return HostDispatch::Daemon(forwarded);
            }
        }
    }

    if let Some(first) = args.get(1) {
        if first == OsStr::new(CTL_SUBCOMMAND) {
            let mut forwarded = Vec::with_capacity(args.len());
            forwarded.push(OsString::from(CTL_BIN_NAME));
            forwarded.extend(args.get(2..).unwrap_or(&[]).iter().cloned());
            return HostDispatch::Ctl(forwarded);
        }
        if first == OsStr::new(INTERNAL_DAEMON_ARG) {
            let mut forwarded = Vec::with_capacity(args.len());
            forwarded.push(OsString::from(DAEMON_BIN_NAME));
            forwarded.extend(args.get(2..).unwrap_or(&[]).iter().cloned());
            return HostDispatch::Daemon(forwarded);
        }
    }

    HostDispatch::Server
}

#[cfg(test)]
mod tests {
    use std::env;
    use std::error::Error;
    use std::ffi::OsString;
    use std::path::PathBuf;

    use super::{HostDispatch, INTERNAL_DAEMON_ARG, classify_invocation, resolve_daemon_command};

    fn os_args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn classifies_argv0_and_explicit_subcommand_invocations() {
        assert_eq!(
            classify_invocation(&os_args(&["/run/beamshift/beamshift-git-askpass", "Pass:"])),
            HostDispatch::GitAskpass
        );
        assert_eq!(
            classify_invocation(&os_args(&["/nix/store/x/bin/beamshift-ctl", "status"])),
            HostDispatch::Ctl(os_args(&["/nix/store/x/bin/beamshift-ctl", "status"]))
        );
        assert_eq!(
            classify_invocation(&os_args(&["beamshift", "ctl", "status", "--json"])),
            HostDispatch::Ctl(os_args(&["beamshift-ctl", "status", "--json"]))
        );
        assert_eq!(
            classify_invocation(&os_args(&[
                "/nix/store/x/bin/beamshift-daemon",
                "--data-dir",
                "/tmp/d"
            ])),
            HostDispatch::Daemon(os_args(&["beamshift-daemon", "--data-dir", "/tmp/d"]))
        );
        assert_eq!(
            classify_invocation(&os_args(&[
                "beamshift-daemon",
                INTERNAL_DAEMON_ARG,
                "--data-dir",
                "/tmp/d"
            ])),
            HostDispatch::Daemon(os_args(&["beamshift-daemon", "--data-dir", "/tmp/d"]))
        );
        assert_eq!(
            classify_invocation(&os_args(&[
                "/nix/store/x/bin/beamshift",
                INTERNAL_DAEMON_ARG,
                "--data-dir",
                "/tmp/d"
            ])),
            HostDispatch::Daemon(os_args(&["beamshift-daemon", "--data-dir", "/tmp/d"]))
        );
        assert_eq!(
            classify_invocation(&os_args(&["beamshift", "--foreground"])),
            HostDispatch::Server
        );
        assert_eq!(
            classify_invocation(&os_args(&["beamshift-server"])),
            HostDispatch::Server
        );
    }

    #[test]
    fn resolve_daemon_command_defaults_to_current_exe_internal_daemon() -> Result<(), Box<dyn Error>>
    {
        let default_cmd = resolve_daemon_command(None)?;
        assert_eq!(default_cmd.program, env::current_exe()?);
        assert_eq!(default_cmd.args, vec![OsString::from(INTERNAL_DAEMON_ARG)]);

        let explicit = PathBuf::from("/custom/beamshift-daemon");
        let explicit_cmd = resolve_daemon_command(Some(explicit.clone()))?;
        assert_eq!(explicit_cmd.program, explicit);
        assert!(explicit_cmd.args.is_empty());
        Ok(())
    }
}
