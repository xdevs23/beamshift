// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;
use std::env;
use std::ffi::OsStr;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use sha2::{Digest, Sha256};

use crate::error::{HarnessError, HarnessResult};

pub const REPO_MARKER: &str = "tools/visual-harness/Cargo.toml";
pub const HARNESS_CACHE_REL: &str = ".cache/visual-harness";
pub const SCRATCH_PATH_MAX_BYTES: usize = 61;

#[derive(Debug, Clone)]
pub struct LauncherEnv {
    pub repo_root: PathBuf,
    pub canonical_repo_root: PathBuf,
    pub harness_dir: PathBuf,
    pub chromium_bin: PathBuf,
    pub fontconfig_file: PathBuf,
    pub web_dist: PathBuf,
    pub fonts_dir: PathBuf,
    pub system: String,
    pub scratch_dir: PathBuf,
    pub home_dir: PathBuf,
    pub xdg_cache_home: PathBuf,
    pub xdg_config_home: PathBuf,
    pub xdg_data_home: PathBuf,
    pub flake_lock_path: PathBuf,
}

impl LauncherEnv {
    pub fn load() -> HarnessResult<Self> {
        let marker = env::var("BEAMSHIFT_VH_LAUNCHER").ok();
        if marker.as_deref() != Some("1") {
            return Err(HarnessError::MissingLauncherEnv {
                missing: "BEAMSHIFT_VH_LAUNCHER",
            });
        }
        let repo_root =
            env::current_dir().map_err(|err| HarnessError::io("resolve current directory", err))?;
        if !repo_root.join(REPO_MARKER).is_file() {
            return Err(HarnessError::WrongWorkingDirectory {
                marker: REPO_MARKER,
                cwd: repo_root,
            });
        }
        let canonical_repo_root =
            fs::canonicalize(&repo_root).unwrap_or_else(|_| repo_root.clone());
        let chromium_bin = required_path_env("BEAMSHIFT_VH_CHROMIUM")?;
        let fontconfig_file = required_path_env("BEAMSHIFT_VH_FONTCONFIG_FILE")?;
        let web_dist = required_path_env("BEAMSHIFT_VH_WEB_DIST")?;
        let fonts_dir = required_path_env("BEAMSHIFT_VH_FONTS_DIR")?;
        let system = required_string_env("BEAMSHIFT_VH_SYSTEM")?;
        let scratch_dir = required_path_env("BEAMSHIFT_VH_SCRATCH_DIR")?;
        let home_dir = required_path_env("HOME")?;
        let xdg_cache_home = required_path_env("XDG_CACHE_HOME")?;
        let xdg_config_home = required_path_env("XDG_CONFIG_HOME")?;
        let xdg_data_home = required_path_env("XDG_DATA_HOME")?;

        let scratch_bytes = scratch_dir.as_os_str().as_encoded_bytes().len();
        if scratch_bytes > SCRATCH_PATH_MAX_BYTES {
            return Err(HarnessError::ScratchPathTooLong {
                path: scratch_dir,
                byte_len: scratch_bytes,
                limit: SCRATCH_PATH_MAX_BYTES,
            });
        }

        let harness_dir = repo_root.join(HARNESS_CACHE_REL);
        ensure_private_dir(&harness_dir)?;
        let flake_lock_path = repo_root.join("flake.lock");

        Ok(Self {
            repo_root,
            canonical_repo_root,
            harness_dir,
            chromium_bin,
            fontconfig_file,
            web_dist,
            fonts_dir,
            system,
            scratch_dir,
            home_dir,
            xdg_cache_home,
            xdg_config_home,
            xdg_data_home,
            flake_lock_path,
        })
    }

    pub fn captures_dir(&self) -> PathBuf {
        self.harness_dir.join("captures")
    }

    pub fn comparisons_dir(&self) -> PathBuf {
        self.harness_dir.join("comparisons")
    }

    pub fn exports_dir(&self) -> PathBuf {
        self.harness_dir.join("exports")
    }

    pub fn relative_to_repo(&self, path: &Path) -> String {
        path.strip_prefix(&self.repo_root).map_or_else(
            |_| {
                path.strip_prefix(&self.canonical_repo_root).map_or_else(
                    |_| path.display().to_string(),
                    |rel| rel.display().to_string(),
                )
            },
            |rel| rel.display().to_string(),
        )
    }

    pub fn redact_paths(&self, text: &str) -> String {
        let mut out = text.to_owned();
        let replacements = [
            (self.harness_dir.display().to_string(), "<harness>"),
            (self.scratch_dir.display().to_string(), "<scratch>"),
            (self.canonical_repo_root.display().to_string(), "<repo>"),
            (self.repo_root.display().to_string(), "<repo>"),
        ];
        for (needle, replacement) in replacements {
            if !needle.is_empty() {
                out = out.replace(&needle, replacement);
            }
        }
        out
    }
}

fn required_string_env(key: &'static str) -> HarnessResult<String> {
    match env::var(key) {
        Ok(value) if !value.trim().is_empty() => Ok(value),
        Ok(_) | Err(_) => Err(HarnessError::MissingLauncherEnv { missing: key }),
    }
}

fn required_path_env(key: &'static str) -> HarnessResult<PathBuf> {
    required_string_env(key).map(PathBuf::from)
}

pub fn validate_safe_name(kind: &'static str, value: &str) -> HarnessResult<()> {
    let bytes = value.as_bytes();
    let valid_len = !bytes.is_empty() && bytes.len() <= 101;
    let first_ok = bytes.first().is_some_and(u8::is_ascii_alphanumeric);
    let rest_ok = bytes
        .iter()
        .skip(1)
        .all(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_');
    if valid_len && first_ok && rest_ok {
        Ok(())
    } else {
        Err(HarnessError::InvalidName {
            kind,
            value: value.to_owned(),
        })
    }
}

pub fn validate_single_filename(kind: &'static str, value: &str) -> HarnessResult<()> {
    if value.is_empty() || value.contains('/') || value.contains('\\') || value.contains('\0') {
        return Err(HarnessError::InvalidName {
            kind,
            value: value.to_owned(),
        });
    }
    let mut comps = Path::new(value).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(HarnessError::InvalidName {
            kind,
            value: value.to_owned(),
        }),
    }
}

pub fn parse_port_str(raw: &str) -> HarnessResult<u16> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(HarnessError::InvalidPort {
            value: raw.to_owned(),
        });
    }
    let port = raw.parse::<u16>().map_err(|_| HarnessError::InvalidPort {
        value: raw.to_owned(),
    })?;
    if port < 1024 {
        return Err(HarnessError::InvalidPort {
            value: raw.to_owned(),
        });
    }
    Ok(port)
}

pub fn checked_usize_from_u32(val: u32, label: &str) -> HarnessResult<usize> {
    usize::try_from(val)
        .map_err(|_| HarnessError::overflow(format!("{label}: {val} exceeds usize")))
}

pub fn checked_usize_from_u64(val: u64, label: &str) -> HarnessResult<usize> {
    usize::try_from(val)
        .map_err(|_| HarnessError::overflow(format!("{label}: {val} exceeds usize")))
}

pub fn checked_u64_from_usize(val: usize, label: &str) -> HarnessResult<u64> {
    u64::try_from(val).map_err(|_| HarnessError::overflow(format!("{label}: {val} exceeds u64")))
}

fn is_shared_cache_root(path: &Path) -> bool {
    path.file_name() == Some(OsStr::new(".cache"))
}

pub fn ensure_dir_exists(path: &Path) -> HarnessResult<()> {
    if path.exists() {
        return Ok(());
    }
    fs::create_dir_all(path)
        .map_err(|err| HarnessError::io(format!("create directory {}", path.display()), err))
}

pub fn ensure_private_dir(path: &Path) -> HarnessResult<()> {
    if is_shared_cache_root(path) {
        return ensure_dir_exists(path);
    }
    if path.exists() {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(|err| HarnessError::io(format!("chmod 0700 {}", path.display()), err))?;
        return Ok(());
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        ensure_private_dir(parent)?;
    }
    DirBuilder::new()
        .mode(0o700)
        .create(path)
        .map_err(|err| HarnessError::io(format!("create directory {}", path.display()), err))?;
    Ok(())
}

pub fn create_exclusive_private_dir(path: &Path) -> HarnessResult<()> {
    if path.exists() {
        return Err(HarnessError::ExistingOutput {
            path: path.to_path_buf(),
        });
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        ensure_private_dir(parent)?;
    }
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            Err(HarnessError::ExistingOutput {
                path: path.to_path_buf(),
            })
        }
        Err(err) => Err(HarnessError::io(
            format!("create exclusive directory {}", path.display()),
            err,
        )),
    }
}

pub fn write_private_file(path: &Path, bytes: &[u8]) -> HarnessResult<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        ensure_private_dir(parent)?;
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .map_err(|err| HarnessError::io(format!("open {}", path.display()), err))?;
    file.write_all(bytes)
        .map_err(|err| HarnessError::io(format!("write {}", path.display()), err))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .map_err(|err| HarnessError::io(format!("chmod 0600 {}", path.display()), err))?;
    Ok(())
}

pub fn normalize_path_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.clear();
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub fn sha256_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex_encode(&digest)
}

pub fn sha256_file(path: &Path) -> HarnessResult<String> {
    let bytes =
        fs::read(path).map_err(|err| HarnessError::io(format!("read {}", path.display()), err))?;
    Ok(sha256_bytes(&bytes))
}

pub fn sha256_json<T: serde::Serialize>(value: &T) -> HarnessResult<String> {
    let bytes = serde_json::to_vec(value)
        .map_err(|err| HarnessError::json("serialize value for digest", err))?;
    Ok(sha256_bytes(&bytes))
}

pub fn sha256_dir(root: &Path) -> HarnessResult<String> {
    let mut entries = BTreeMap::<String, String>::new();
    collect_dir_hashes(root, root, &mut entries)?;
    sha256_json(&entries)
}

fn collect_dir_hashes(
    base: &Path,
    current: &Path,
    out: &mut BTreeMap<String, String>,
) -> HarnessResult<()> {
    let read_dir = fs::read_dir(current)
        .map_err(|err| HarnessError::io(format!("read directory {}", current.display()), err))?;
    let mut paths = Vec::new();
    for entry_res in read_dir {
        let entry = entry_res
            .map_err(|err| HarnessError::io(format!("read entry in {}", current.display()), err))?;
        paths.push(entry.path());
    }
    paths.sort();
    for path in paths {
        let rel = path
            .strip_prefix(base)
            .map_or_else(|_| path.display().to_string(), |r| r.display().to_string());
        if path.is_dir() {
            collect_dir_hashes(base, &path, out)?;
        } else if path.is_file() {
            let hash = sha256_file(&path)?;
            if out.insert(rel.clone(), hash).is_some() {
                return Err(HarnessError::assertion(format!(
                    "duplicate directory entry encountered while hashing: {rel}"
                )));
            }
        }
    }
    Ok(())
}

pub fn run_command_stdout(program: &str, args: &[&str], cwd: &Path) -> HarnessResult<String> {
    let output = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|err| HarnessError::io(format!("spawn {program}"), err))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(HarnessError::CommandFailed {
            command: format!("{program} {}", args.join(" ")),
            detail: stderr,
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(char::from(HEX[usize::from(byte >> 4)]));
        out.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    out
}
