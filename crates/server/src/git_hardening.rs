// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;
use tracing::warn;

pub(crate) const OFFLINE_GIT_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const NETWORK_GIT_TIMEOUT: Duration = Duration::from_secs(120);
pub(crate) const CONFIG_INSPECT_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const MAX_CONFIG_LIST_BYTES: usize = 2 * 1024 * 1024;
pub(crate) const MAX_REPO_STDOUT_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const MAX_STDERR_BYTES: usize = 512 * 1024;

const MAX_POINTER_FILE_BYTES: u64 = 4096;
const POST_KILL_STDERR_GRACE: Duration = Duration::from_millis(50);
const CHILD_WAIT_POLL_STEP: Duration = Duration::from_millis(10);

const FIXED_BASE_OVERRIDES: &[(&str, &str)] = &[
    ("core.hooksPath", "/dev/null"),
    ("core.fsmonitor", "false"),
    ("core.untrackedCache", "false"),
    ("core.askPass", ""),
    ("core.pager", "cat"),
    ("core.editor", "false"),
    ("core.alternateRefsCommand", ""),
    ("core.gitProxy", ""),
    ("diff.external", ""),
    ("protocol.ext.allow", "never"),
    ("credential.interactive", "never"),
    ("gpg.program", ""),
    ("uploadpack.packObjectsHook", ""),
];

#[derive(Debug, Clone, Copy)]
pub(crate) enum ConfigInspectTarget<'a> {
    None,
    GitDir(&'a Path),
    WorkTreeDir(&'a Path),
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum HardeningProfile<'a> {
    Offline,
    Network {
        allow_protocols: &'a str,
        inherit_global_config: bool,
    },
}

pub(crate) struct CapturedGitOutput {
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
    pub(crate) status: ExitStatus,
    pub(crate) stdout_truncated: bool,
    pub(crate) stdout_skipped_bytes: usize,
}

#[derive(Debug)]
pub(crate) enum HardenedGitExecError {
    UnsafeConfigFile { path: PathBuf },
    ConfigInspectFailed { status: Option<i32>, stderr: String },
    DubiousOwnership,
    OutputTooLarge,
    TimedOut { timeout: Duration },
    Cancelled,
    Spawn(io::Error),
    ReadOutput(io::Error),
}

struct StdoutCapture {
    bytes: Vec<u8>,
    truncated: bool,
    skipped_bytes: usize,
}

struct StderrCapture {
    bytes: Vec<u8>,
    truncated: bool,
}

enum PipeEvent {
    Stdout(io::Result<StdoutCapture>),
    Stderr(io::Result<StderrCapture>),
}

#[derive(Debug, Clone)]
pub(crate) enum GitExecWait {
    Timeout(Duration),
    Cancellable(CancellationToken),
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct GitOutputBounds {
    pub(crate) max_stdout_bytes: usize,
    pub(crate) max_stderr_bytes: usize,
    pub(crate) allow_stdout_truncation: bool,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct GitExecLimits {
    pub(crate) max_stdout_bytes: usize,
    pub(crate) max_stderr_bytes: usize,
    pub(crate) allow_stdout_truncation: bool,
    pub(crate) timeout: Duration,
}

pub(crate) fn is_dubious_ownership_stderr(stderr: &str) -> bool {
    stderr.to_ascii_lowercase().contains("dubious ownership")
}

pub(crate) fn run_hardened_git_command(
    target: ConfigInspectTarget<'_>,
    profile: HardeningProfile<'_>,
    extra_overrides: &[(&str, &str)],
    limits: GitExecLimits,
    configure: impl FnOnce(&mut Command) -> &mut Command,
) -> Result<CapturedGitOutput, HardenedGitExecError> {
    run_hardened_git_command_window(target, profile, extra_overrides, 0, limits, configure)
}

struct GitExecRequest<'a> {
    target: ConfigInspectTarget<'a>,
    profile: HardeningProfile<'a>,
    extra_overrides: &'a [(&'a str, &'a str)],
    skip_stdout_bytes: usize,
    bounds: GitOutputBounds,
    wait: GitExecWait,
    stdin_bytes: Option<Vec<u8>>,
}

pub(crate) fn run_hardened_git_command_cancellable(
    target: ConfigInspectTarget<'_>,
    profile: HardeningProfile<'_>,
    extra_overrides: &[(&str, &str)],
    bounds: GitOutputBounds,
    wait: GitExecWait,
    configure: impl FnOnce(&mut Command) -> &mut Command,
) -> Result<CapturedGitOutput, HardenedGitExecError> {
    run_hardened_git_command_inner(
        GitExecRequest {
            target,
            profile,
            extra_overrides,
            skip_stdout_bytes: 0,
            bounds,
            wait,
            stdin_bytes: None,
        },
        configure,
    )
}

pub(crate) fn run_hardened_git_command_with_stdin(
    target: ConfigInspectTarget<'_>,
    profile: HardeningProfile<'_>,
    extra_overrides: &[(&str, &str)],
    limits: GitExecLimits,
    stdin_bytes: Vec<u8>,
    configure: impl FnOnce(&mut Command) -> &mut Command,
) -> Result<CapturedGitOutput, HardenedGitExecError> {
    let bounds = GitOutputBounds {
        max_stdout_bytes: limits.max_stdout_bytes,
        max_stderr_bytes: limits.max_stderr_bytes,
        allow_stdout_truncation: limits.allow_stdout_truncation,
    };
    run_hardened_git_command_inner(
        GitExecRequest {
            target,
            profile,
            extra_overrides,
            skip_stdout_bytes: 0,
            bounds,
            wait: GitExecWait::Timeout(limits.timeout),
            stdin_bytes: Some(stdin_bytes),
        },
        configure,
    )
}

pub(crate) fn run_hardened_git_command_window(
    target: ConfigInspectTarget<'_>,
    profile: HardeningProfile<'_>,
    extra_overrides: &[(&str, &str)],
    skip_stdout_bytes: usize,
    limits: GitExecLimits,
    configure: impl FnOnce(&mut Command) -> &mut Command,
) -> Result<CapturedGitOutput, HardenedGitExecError> {
    let bounds = GitOutputBounds {
        max_stdout_bytes: limits.max_stdout_bytes,
        max_stderr_bytes: limits.max_stderr_bytes,
        allow_stdout_truncation: limits.allow_stdout_truncation,
    };
    run_hardened_git_command_inner(
        GitExecRequest {
            target,
            profile,
            extra_overrides,
            skip_stdout_bytes,
            bounds,
            wait: GitExecWait::Timeout(limits.timeout),
            stdin_bytes: None,
        },
        configure,
    )
}

fn run_hardened_git_command_inner(
    request: GitExecRequest<'_>,
    configure: impl FnOnce(&mut Command) -> &mut Command,
) -> Result<CapturedGitOutput, HardenedGitExecError> {
    let GitExecRequest {
        target,
        profile,
        extra_overrides,
        skip_stdout_bytes,
        bounds,
        wait,
        stdin_bytes,
    } = request;
    let inspect_timeout = match &wait {
        GitExecWait::Timeout(timeout) => (*timeout).min(CONFIG_INSPECT_TIMEOUT),
        GitExecWait::Cancellable(cancel) => {
            if cancel.is_cancelled() {
                return Err(HardenedGitExecError::Cancelled);
            }
            CONFIG_INSPECT_TIMEOUT
        }
    };
    let dynamic_overrides = inspect_neutralization_overrides(target, inspect_timeout)?;

    let mut overrides: Vec<(String, String)> = Vec::with_capacity(
        FIXED_BASE_OVERRIDES.len() + extra_overrides.len() + dynamic_overrides.len() + 2,
    );
    for &(key, value) in FIXED_BASE_OVERRIDES {
        overrides.push((key.to_owned(), value.to_owned()));
    }
    match profile {
        HardeningProfile::Offline => {
            overrides.push((String::from("credential.helper"), String::new()));
            overrides.push((String::from("core.sshCommand"), String::from("/bin/false")));
        }
        HardeningProfile::Network {
            inherit_global_config: false,
            ..
        } => {
            overrides.push((String::from("credential.helper"), String::new()));
        }
        HardeningProfile::Network {
            inherit_global_config: true,
            ..
        } => {}
    }
    for &(key, value) in extra_overrides {
        overrides.push((key.to_owned(), value.to_owned()));
    }
    overrides.extend(dynamic_overrides);

    let mut cmd = Command::new(beamshift_server::baked_paths::git_bin());
    let prepared = cmd
        .env("LC_ALL", "C")
        .env("LANGUAGE", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_DISCOVERY_ACROSS_FILESYSTEM", "0")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .stdin(if stdin_bytes.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });

    let prepared = match profile {
        HardeningProfile::Offline => prepared
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_ALLOW_PROTOCOL", "")
            .env("GIT_PAGER", "cat"),
        HardeningProfile::Network {
            allow_protocols,
            inherit_global_config,
        } => {
            let prepared = prepared.env("GIT_ALLOW_PROTOCOL", allow_protocols);
            if inherit_global_config {
                prepared
            } else {
                prepared
                    .env("GIT_OPTIONAL_LOCKS", "0")
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
            }
        }
    };

    let prepared = overrides.iter().enumerate().fold(
        prepared.env("GIT_CONFIG_COUNT", overrides.len().to_string()),
        |builder, (idx, (key, value))| {
            builder
                .env(format!("GIT_CONFIG_KEY_{idx}"), key)
                .env(format!("GIT_CONFIG_VALUE_{idx}"), value)
        },
    );

    let prepared = configure(prepared);
    run_command_with_wait_window(prepared, skip_stdout_bytes, bounds, wait, stdin_bytes)
}

fn inspect_neutralization_overrides(
    target: ConfigInspectTarget<'_>,
    timeout: Duration,
) -> Result<Vec<(String, String)>, HardenedGitExecError> {
    if matches!(target, ConfigInspectTarget::None) {
        return Ok(Vec::new());
    }
    validate_config_files(target)?;

    let mut cmd = Command::new(beamshift_server::baked_paths::git_bin());
    let prepared = cmd
        .env("LC_ALL", "C")
        .env("LANGUAGE", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_DISCOVERY_ACROSS_FILESYSTEM", "0")
        .env("GIT_CONFIG_COUNT", "0")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .stdin(Stdio::null());

    let prepared = match target {
        ConfigInspectTarget::None => return Ok(Vec::new()),
        ConfigInspectTarget::GitDir(git_dir) => prepared.arg("--git-dir").arg(git_dir),
        ConfigInspectTarget::WorkTreeDir(repo_dir) => {
            let prepared = if let Some(parent) = repo_dir.parent() {
                prepared.env("GIT_CEILING_DIRECTORIES", parent)
            } else {
                prepared
            };
            prepared.current_dir(repo_dir)
        }
    };
    let prepared = prepared.args(["config", "--includes", "--list", "--null"]);

    let output = run_command_with_timeout_raw(
        prepared,
        MAX_CONFIG_LIST_BYTES,
        MAX_STDERR_BYTES,
        false,
        timeout,
    )?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        if output.status.code() == Some(128) && is_dubious_ownership_stderr(&stderr) {
            return Err(HardenedGitExecError::DubiousOwnership);
        }
        return Err(HardenedGitExecError::ConfigInspectFailed {
            status: output.status.code(),
            stderr,
        });
    }

    parse_config_list_neutralizations(&output.stdout)
}

pub(crate) fn parse_config_list_neutralizations(
    raw_null_list: &[u8],
) -> Result<Vec<(String, String)>, HardenedGitExecError> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut overrides: Vec<(String, String)> = Vec::new();

    for entry in raw_null_list.split(|&byte| byte == 0) {
        if entry.is_empty() {
            continue;
        }
        let key_bytes = match entry.iter().position(|&byte| byte == b'\n') {
            Some(pos) => &entry[..pos],
            None => entry,
        };
        let key = std::str::from_utf8(key_bytes).map_err(|_| {
            HardenedGitExecError::ConfigInspectFailed {
                status: None,
                stderr: String::from("git config key is not valid UTF-8"),
            }
        })?;
        if let Some(replacement) = neutralization_value_for_key(key)
            && seen.insert(key.to_owned())
        {
            overrides.push((key.to_owned(), replacement.to_owned()));
        }
    }

    Ok(overrides)
}

fn neutralization_value_for_key(key: &str) -> Option<&'static str> {
    let (section, rest) = key.split_once('.')?;
    let (subsection, var) = match rest.rsplit_once('.') {
        Some((sub, variable)) => (Some(sub), variable),
        None => (None, rest),
    };

    if section.eq_ignore_ascii_case("filter") && subsection.is_some() {
        if var.eq_ignore_ascii_case("smudge")
            || var.eq_ignore_ascii_case("clean")
            || var.eq_ignore_ascii_case("process")
        {
            return Some("");
        }
        if var.eq_ignore_ascii_case("required") {
            return Some("false");
        }
    } else if section.eq_ignore_ascii_case("diff") && subsection.is_some() {
        if var.eq_ignore_ascii_case("textconv") || var.eq_ignore_ascii_case("command") {
            return Some("");
        }
    } else if section.eq_ignore_ascii_case("merge") && subsection.is_some() {
        if var.eq_ignore_ascii_case("driver") {
            return Some("");
        }
    } else if section.eq_ignore_ascii_case("remote") && subsection.is_some() {
        if var.eq_ignore_ascii_case("uploadpack")
            || var.eq_ignore_ascii_case("receivepack")
            || var.eq_ignore_ascii_case("proxy")
        {
            return Some("");
        }
    } else if section.eq_ignore_ascii_case("credential") {
        if var.eq_ignore_ascii_case("helper") {
            return Some("");
        }
    } else if section.eq_ignore_ascii_case("http") {
        if var.eq_ignore_ascii_case("proxy") {
            return Some("");
        }
        if var.eq_ignore_ascii_case("sslverify") {
            return Some("true");
        }
    } else if section.eq_ignore_ascii_case("gpg") {
        if var.eq_ignore_ascii_case("program") {
            return Some("");
        }
    } else if section.eq_ignore_ascii_case("alias")
        || (section.eq_ignore_ascii_case("uploadpack")
            && var.eq_ignore_ascii_case("packobjectshook"))
    {
        return Some("");
    }

    None
}

fn validate_config_files(target: ConfigInspectTarget<'_>) -> Result<(), HardenedGitExecError> {
    match target {
        ConfigInspectTarget::None => Ok(()),
        ConfigInspectTarget::GitDir(git_dir) => {
            let repo_root = find_enclosing_repo_storage_dir(git_dir);
            validate_git_dir_config_files(git_dir, repo_root.as_deref())
        }
        ConfigInspectTarget::WorkTreeDir(repo_dir) => {
            let repo_root = find_enclosing_repo_storage_dir(repo_dir);
            let dot_git = repo_dir.join(".git");
            match fs::symlink_metadata(&dot_git) {
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(_) => Err(HardenedGitExecError::UnsafeConfigFile { path: dot_git }),
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        let Some(allowed_root) = repo_root.as_deref() else {
                            return Err(HardenedGitExecError::UnsafeConfigFile { path: dot_git });
                        };
                        let resolved = resolve_confined_symlink_dir(&dot_git, allowed_root)
                            .ok_or_else(|| HardenedGitExecError::UnsafeConfigFile {
                                path: dot_git.clone(),
                            })?;
                        return validate_git_dir_config_files(&resolved, Some(allowed_root));
                    }
                    if meta.is_dir() {
                        validate_git_dir_config_files(&dot_git, repo_root.as_deref())
                    } else if meta.file_type().is_file() {
                        let pointer = read_bounded_text_file(&dot_git)?;
                        let Some(raw_target) = pointer
                            .lines()
                            .next()
                            .and_then(|line| line.strip_prefix("gitdir:"))
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                        else {
                            return Ok(());
                        };
                        let resolved = resolve_relative_path(repo_dir, Path::new(raw_target));
                        let effective_root =
                            repo_root.or_else(|| find_enclosing_repo_storage_dir(&resolved));
                        validate_git_dir_config_files(&resolved, effective_root.as_deref())
                    } else {
                        Err(HardenedGitExecError::UnsafeConfigFile { path: dot_git })
                    }
                }
            }
        }
    }
}

fn validate_git_dir_config_files(
    git_dir: &Path,
    allowed_repo_root: Option<&Path>,
) -> Result<(), HardenedGitExecError> {
    check_optional_regular_file(&git_dir.join("config"), allowed_repo_root)?;
    check_optional_regular_file(&git_dir.join("config.worktree"), allowed_repo_root)?;

    let commondir_file = git_dir.join("commondir");
    match fs::symlink_metadata(&commondir_file) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(HardenedGitExecError::UnsafeConfigFile {
            path: commondir_file,
        }),
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(HardenedGitExecError::UnsafeConfigFile {
                    path: commondir_file,
                });
            }
            let raw_common = read_bounded_text_file(&commondir_file)?;
            let trimmed = raw_common.trim();
            if !trimmed.is_empty() {
                let common_dir = resolve_relative_path(git_dir, Path::new(trimmed));
                let common_repo_root = allowed_repo_root
                    .map(Path::to_path_buf)
                    .or_else(|| find_enclosing_repo_storage_dir(&common_dir));
                check_optional_regular_file(
                    &common_dir.join("config"),
                    common_repo_root.as_deref(),
                )?;
            }
            Ok(())
        }
    }
}

fn check_optional_regular_file(
    path: &Path,
    allowed_repo_root: Option<&Path>,
) -> Result<(), HardenedGitExecError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                if let Some(repo_root) = allowed_repo_root
                    && resolve_confined_symlink_regular_file(path, repo_root).is_some()
                {
                    return Ok(());
                }
                return Err(HardenedGitExecError::UnsafeConfigFile {
                    path: path.to_path_buf(),
                });
            }
            if !meta.file_type().is_file() {
                return Err(HardenedGitExecError::UnsafeConfigFile {
                    path: path.to_path_buf(),
                });
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(HardenedGitExecError::UnsafeConfigFile {
            path: path.to_path_buf(),
        }),
    }
}

pub(crate) fn find_enclosing_repo_storage_dir(path: &Path) -> Option<PathBuf> {
    let canonical = fs::canonicalize(path).ok()?;
    for ancestor in canonical.ancestors() {
        let dot_repo = ancestor.join(".repo");
        if let Ok(meta) = fs::symlink_metadata(&dot_repo)
            && !meta.file_type().is_symlink()
            && meta.is_dir()
            && let Ok(canonical_repo) = fs::canonicalize(&dot_repo)
        {
            return Some(canonical_repo);
        }
    }
    None
}

fn resolve_confined_symlink_dir(path: &Path, allowed_root: &Path) -> Option<PathBuf> {
    let canonical = fs::canonicalize(path).ok()?;
    if !canonical.starts_with(allowed_root) {
        return None;
    }
    let meta = fs::symlink_metadata(&canonical).ok()?;
    (!meta.file_type().is_symlink() && meta.is_dir()).then_some(canonical)
}

fn resolve_confined_symlink_regular_file(path: &Path, allowed_root: &Path) -> Option<PathBuf> {
    let canonical = fs::canonicalize(path).ok()?;
    if !canonical.starts_with(allowed_root) {
        return None;
    }
    let meta = fs::symlink_metadata(&canonical).ok()?;
    (!meta.file_type().is_symlink() && meta.file_type().is_file()).then_some(canonical)
}

fn read_bounded_text_file(path: &Path) -> Result<String, HardenedGitExecError> {
    let file = File::open(path).map_err(|_| HardenedGitExecError::UnsafeConfigFile {
        path: path.to_path_buf(),
    })?;
    let mut buf = Vec::new();
    let bytes_read = file
        .take(MAX_POINTER_FILE_BYTES)
        .read_to_end(&mut buf)
        .map_err(|_| HardenedGitExecError::UnsafeConfigFile {
            path: path.to_path_buf(),
        })?;
    if bytes_read == 0 {
        return Ok(String::new());
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn resolve_relative_path(base: &Path, candidate: &Path) -> PathBuf {
    if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        base.join(candidate)
    }
}

fn read_stdout_window(
    mut stdout: impl Read,
    skip_bytes: usize,
    max_bytes: usize,
) -> io::Result<StdoutCapture> {
    let mut skipped_bytes = 0_usize;
    if skip_bytes > 0 {
        let mut discard = [0_u8; 8192];
        while skipped_bytes < skip_bytes {
            let want = (skip_bytes - skipped_bytes).min(discard.len());
            match stdout.read(&mut discard[..want]) {
                Ok(0) => {
                    return Ok(StdoutCapture {
                        bytes: Vec::new(),
                        truncated: false,
                        skipped_bytes,
                    });
                }
                Ok(n) => skipped_bytes += n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(err),
            }
        }
    }
    let mut bytes = Vec::new();
    let max_read = u64::try_from(max_bytes.saturating_add(1)).unwrap_or(u64::MAX);
    let read_len = stdout.by_ref().take(max_read).read_to_end(&mut bytes)?;
    let truncated = read_len > max_bytes;
    if truncated {
        bytes.truncate(max_bytes);
    }
    Ok(StdoutCapture {
        bytes,
        truncated,
        skipped_bytes,
    })
}

fn read_stderr_capped_and_drain(
    mut stderr: impl Read,
    max_bytes: usize,
) -> io::Result<StderrCapture> {
    let mut bytes = Vec::new();
    let limit = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    let read_len = stderr.by_ref().take(limit).read_to_end(&mut bytes)?;
    if read_len > max_bytes {
        bytes.truncate(max_bytes);
    }
    let drained = io::copy(&mut stderr, &mut io::sink())?;
    Ok(StderrCapture {
        bytes,
        truncated: drained > 0,
    })
}

fn kill_and_reap(child: &mut Child) -> io::Result<ExitStatus> {
    #[cfg(unix)]
    if let Ok(pgid) = i32::try_from(child.id())
        && let Err(err) = nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(pgid),
            nix::sys::signal::Signal::SIGKILL,
        )
        && err != nix::errno::Errno::ESRCH
    {
        warn!(%err, pgid, "failed to terminate git process group");
    }
    if let Err(err) = child.kill()
        && err.kind() != io::ErrorKind::InvalidInput
    {
        warn!(%err, "failed to terminate git process");
    }
    child.wait()
}

fn kill_and_reap_best_effort(child: &mut Child) {
    if let Err(err) = kill_and_reap(child) {
        warn!(%err, "failed to reap terminated git process");
    }
}

fn collect_stderr_after_kill(rx: &Receiver<PipeEvent>, existing: Option<StderrCapture>) -> Vec<u8> {
    if let Some(capture) = existing {
        return capture.bytes;
    }
    match rx.recv_timeout(POST_KILL_STDERR_GRACE) {
        Ok(PipeEvent::Stderr(Ok(capture))) => capture.bytes,
        Ok(PipeEvent::Stdout(_) | PipeEvent::Stderr(Err(_)))
        | Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => Vec::new(),
    }
}

enum WaitDeadline {
    Timed {
        deadline: Instant,
        timeout: Duration,
    },
    Cancellable(CancellationToken),
}

impl WaitDeadline {
    fn from_wait(wait: GitExecWait) -> Self {
        match wait {
            GitExecWait::Timeout(timeout) => Self::Timed {
                deadline: Instant::now() + timeout,
                timeout,
            },
            GitExecWait::Cancellable(cancel) => Self::Cancellable(cancel),
        }
    }

    fn next_step(&self) -> Result<Duration, HardenedGitExecError> {
        match self {
            Self::Timed { deadline, timeout } => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    Err(HardenedGitExecError::TimedOut { timeout: *timeout })
                } else {
                    Ok(remaining)
                }
            }
            Self::Cancellable(cancel) => {
                if cancel.is_cancelled() {
                    Err(HardenedGitExecError::Cancelled)
                } else {
                    Ok(CHILD_WAIT_POLL_STEP)
                }
            }
        }
    }

    fn check_ready(&self) -> Result<(), HardenedGitExecError> {
        self.next_step().map(|_| ())
    }

    fn is_cancelled_mode(&self) -> bool {
        matches!(self, Self::Cancellable(_))
    }
}

fn wait_child_with_wait(
    child: &mut Child,
    wait: &WaitDeadline,
) -> Result<ExitStatus, HardenedGitExecError> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => match wait.next_step() {
                Ok(remaining) => thread::sleep(remaining.min(CHILD_WAIT_POLL_STEP)),
                Err(err) => {
                    kill_and_reap_best_effort(child);
                    return Err(err);
                }
            },
            Err(source) => {
                kill_and_reap_best_effort(child);
                return Err(HardenedGitExecError::ReadOutput(source));
            }
        }
    }
}

pub(crate) fn run_command_with_timeout_raw(
    cmd: &mut Command,
    max_stdout_bytes: usize,
    max_stderr_bytes: usize,
    allow_stdout_truncation: bool,
    timeout: Duration,
) -> Result<CapturedGitOutput, HardenedGitExecError> {
    run_command_with_wait_window(
        cmd,
        0,
        GitOutputBounds {
            max_stdout_bytes,
            max_stderr_bytes,
            allow_stdout_truncation,
        },
        GitExecWait::Timeout(timeout),
        None,
    )
}

fn spawn_pipe_readers(
    child: &mut Child,
    skip_stdout_bytes: usize,
    max_stdout_bytes: usize,
    max_stderr_bytes: usize,
) -> (
    Receiver<PipeEvent>,
    Option<thread::JoinHandle<()>>,
    Option<thread::JoinHandle<()>>,
) {
    let (tx, rx) = mpsc::channel::<PipeEvent>();
    let stdout_handle = child.stdout.take().map(|stdout| {
        let sender = tx.clone();
        thread::spawn(move || {
            let result = read_stdout_window(stdout, skip_stdout_bytes, max_stdout_bytes);
            if sender.send(PipeEvent::Stdout(result)).is_err() {}
        })
    });
    let stderr_handle = child.stderr.take().map(|stderr| {
        let sender = tx.clone();
        thread::spawn(move || {
            let result = read_stderr_capped_and_drain(stderr, max_stderr_bytes);
            if sender.send(PipeEvent::Stderr(result)).is_err() {}
        })
    });
    drop(tx);
    (rx, stdout_handle, stderr_handle)
}

fn join_pipe_reader(handle: Option<thread::JoinHandle<()>>, label: &str) {
    if let Some(handle) = handle
        && handle.join().is_err()
    {
        warn!(pipe = label, "git output reader thread panicked");
    }
}

fn spawn_stdin_writer(
    child: &mut Child,
    stdin_bytes: Option<Vec<u8>>,
) -> Option<thread::JoinHandle<io::Result<()>>> {
    let bytes = stdin_bytes?;
    child
        .stdin
        .take()
        .map(|mut stdin| thread::spawn(move || stdin.write_all(&bytes)))
}

fn join_stdin_writer(
    handle: Option<thread::JoinHandle<io::Result<()>>>,
    child_succeeded: bool,
) -> Result<(), HardenedGitExecError> {
    let Some(handle) = handle else {
        return Ok(());
    };
    match handle.join() {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) if !child_succeeded && err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Ok(Err(err)) => {
            if child_succeeded {
                Err(HardenedGitExecError::ReadOutput(err))
            } else {
                warn!(%err, "git stdin writer failed while child exited with error");
                Ok(())
            }
        }
        Err(_) => {
            warn!("git stdin writer thread panicked");
            if child_succeeded {
                Err(HardenedGitExecError::ReadOutput(io::Error::other(
                    "git stdin writer thread panicked",
                )))
            } else {
                Ok(())
            }
        }
    }
}

fn run_command_with_wait_window(
    cmd: &mut Command,
    skip_stdout_bytes: usize,
    bounds: GitOutputBounds,
    wait: GitExecWait,
    stdin_bytes: Option<Vec<u8>>,
) -> Result<CapturedGitOutput, HardenedGitExecError> {
    let wait_deadline = WaitDeadline::from_wait(wait);
    wait_deadline.check_ready()?;

    #[cfg(unix)]
    let cmd = cmd.process_group(0);
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(HardenedGitExecError::Spawn)?;

    let stdin_handle = spawn_stdin_writer(&mut child, stdin_bytes);

    let (rx, stdout_handle, stderr_handle) = spawn_pipe_readers(
        &mut child,
        skip_stdout_bytes,
        bounds.max_stdout_bytes,
        bounds.max_stderr_bytes,
    );

    let mut stdout_capture = stdout_handle.is_none().then_some(StdoutCapture {
        bytes: Vec::new(),
        truncated: false,
        skipped_bytes: 0,
    });
    let mut stderr_capture = stderr_handle.is_none().then_some(StderrCapture {
        bytes: Vec::new(),
        truncated: false,
    });

    while stdout_capture.is_none() || stderr_capture.is_none() {
        let step = match wait_deadline.next_step() {
            Ok(step) => step,
            Err(err) => {
                kill_and_reap_best_effort(&mut child);
                return Err(err);
            }
        };
        match rx.recv_timeout(step) {
            Ok(PipeEvent::Stdout(Ok(capture))) => {
                let truncated = capture.truncated;
                stdout_capture = Some(capture);
                if truncated {
                    let status =
                        kill_and_reap(&mut child).map_err(HardenedGitExecError::ReadOutput)?;
                    if !bounds.allow_stdout_truncation {
                        return Err(HardenedGitExecError::OutputTooLarge);
                    }
                    let stderr_bytes = collect_stderr_after_kill(&rx, stderr_capture);
                    let (stdout_bytes, stdout_skipped_bytes) = stdout_capture
                        .map_or((Vec::new(), 0), |item| (item.bytes, item.skipped_bytes));
                    return Ok(CapturedGitOutput {
                        stdout: stdout_bytes,
                        stderr: stderr_bytes,
                        status,
                        stdout_truncated: true,
                        stdout_skipped_bytes,
                    });
                }
            }
            Ok(PipeEvent::Stdout(Err(source)) | PipeEvent::Stderr(Err(source))) => {
                kill_and_reap_best_effort(&mut child);
                return Err(HardenedGitExecError::ReadOutput(source));
            }
            Ok(PipeEvent::Stderr(Ok(capture))) => {
                if capture.truncated {
                    warn!("git stderr exceeded retained cap and was drained");
                }
                stderr_capture = Some(capture);
            }
            Err(RecvTimeoutError::Timeout) => {
                if wait_deadline.is_cancelled_mode() {
                    continue;
                }
                if let Err(err) = wait_deadline.next_step() {
                    kill_and_reap_best_effort(&mut child);
                    return Err(err);
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                kill_and_reap_best_effort(&mut child);
                return Err(HardenedGitExecError::ReadOutput(io::Error::other(
                    "git output reader terminated unexpectedly",
                )));
            }
        }
    }

    let status = wait_child_with_wait(&mut child, &wait_deadline)?;
    join_pipe_reader(stdout_handle, "stdout");
    join_pipe_reader(stderr_handle, "stderr");
    join_stdin_writer(stdin_handle, status.success())?;

    let (stdout_bytes, stdout_skipped_bytes) =
        stdout_capture.map_or((Vec::new(), 0), |item| (item.bytes, item.skipped_bytes));
    let stderr_bytes = stderr_capture.map_or_else(Vec::new, |item| item.bytes);

    Ok(CapturedGitOutput {
        stdout: stdout_bytes,
        stderr: stderr_bytes,
        status,
        stdout_truncated: false,
        stdout_skipped_bytes,
    })
}
