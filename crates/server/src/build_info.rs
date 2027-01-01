// SPDX-License-Identifier: AGPL-3.0-only

use std::borrow::Cow;
use std::env;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;

use beamshift_contracts::{
    ComponentKind, ComponentUpdateDecision, ComponentVersions, compare_component_hash,
    effective_web_assets_hash, normalize_component_hash,
};
use sha2::{Digest, Sha256};

pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const WEB_ASSETS_HASH: &str = env!("BEAMSHIFT_WEB_ASSETS_HASH");
pub const SERVER_BUILD_HASH: &str = env!("BEAMSHIFT_SERVER_BUILD_HASH");
pub const DAEMON_BUILD_HASH: &str = env!("BEAMSHIFT_DAEMON_BUILD_HASH");
pub const AGENTD_BUILD_HASH: &str = env!("BEAMSHIFT_AGENTD_BUILD_HASH");

pub const RUNTIME_ENV_KEYS: &[&str] = &[
    "BEAMSHIFT_AGENTIC_VM_FLAKE",
    "BEAMSHIFT_CHROMIUM_BIN",
    "BEAMSHIFT_DAEMON_BIN",
    "BEAMSHIFT_FONTS_DIR",
    "BEAMSHIFT_HARNESS_MANIFEST",
    "BEAMSHIFT_NIX_BIN",
    "BEAMSHIFT_VM_ATTACH",
    "BEAMSHIFT_VM_FLAKE_ATTR",
    "BEAMSHIFT_VM_LAUNCHER",
    "BEAMSHIFT_VM_MANAGER",
];

const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";
const CURRENT_EXE_PROC_PATH: &str = "/proc/self/exe";
const UNPINNED_PLACEHOLDER_HASHES: &[&str] = &["dev", "unknown", "unpinned", "placeholder"];

#[must_use]
pub fn component_versions() -> ComponentVersions {
    ComponentVersions::new()
        .with_known(ComponentKind::WebAssets, WEB_ASSETS_HASH)
        .with_known(ComponentKind::Server, SERVER_BUILD_HASH)
        .with_known(ComponentKind::Daemon, DAEMON_BUILD_HASH)
        .with_known(ComponentKind::Agentd, AGENTD_BUILD_HASH)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildHashProvenance {
    Pinned,
    Unpinned,
}

impl BuildHashProvenance {
    #[must_use]
    pub fn from_component_hash(hash: &str) -> Self {
        let Some(trimmed) = normalize_component_hash(Some(hash)) else {
            return Self::Unpinned;
        };
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("dev-") || UNPINNED_PLACEHOLDER_HASHES.contains(&lower.as_str()) {
            Self::Unpinned
        } else {
            Self::Pinned
        }
    }
}

#[must_use]
pub fn is_pinned_component_hash(hash: &str) -> bool {
    BuildHashProvenance::from_component_hash(hash) == BuildHashProvenance::Pinned
}

#[must_use]
pub fn hash_runtime_env<'a>(mut lookup: impl FnMut(&str) -> Option<Cow<'a, OsStr>>) -> String {
    let mut hasher = Sha256::new();
    for &key in RUNTIME_ENV_KEYS {
        hasher.update(key.as_bytes());
        match lookup(key) {
            Some(value) if !value.is_empty() => {
                let bytes = value.as_encoded_bytes();
                let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
                hasher.update(b"=");
                hasher.update(len.to_le_bytes());
                hasher.update(bytes);
            }
            Some(_) | None => {
                hasher.update(b"!");
            }
        }
        hasher.update(b"\0");
    }
    encode_hex(&hasher.finalize())
}

#[must_use]
pub fn current_runtime_env_sha256() -> String {
    hash_runtime_env(|key| env::var_os(key).map(Cow::Owned))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffIdentityDecision {
    SkipSameBuild,
    HandoffRequired,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerBuildIdentity {
    pub version: String,
    pub web_assets_hash: String,
    pub components: ComponentVersions,
    pub executable_sha256: Option<String>,
    pub runtime_env_sha256: Option<String>,
}

impl ServerBuildIdentity {
    #[must_use]
    pub fn current_metadata() -> Self {
        Self {
            version: SERVER_VERSION.to_owned(),
            web_assets_hash: WEB_ASSETS_HASH.to_owned(),
            components: component_versions(),
            executable_sha256: None,
            runtime_env_sha256: Some(current_runtime_env_sha256()),
        }
    }

    #[must_use]
    pub fn with_executable_sha256(mut self, executable_sha256: Option<String>) -> Self {
        self.executable_sha256 = executable_sha256;
        self
    }

    #[must_use]
    pub fn build_hash_provenance(&self) -> BuildHashProvenance {
        if self
            .components
            .get_known(ComponentKind::Server)
            .is_some_and(is_pinned_component_hash)
            && self
                .components
                .iter()
                .all(|(_, hash)| is_pinned_component_hash(hash))
        {
            BuildHashProvenance::Pinned
        } else {
            BuildHashProvenance::Unpinned
        }
    }

    #[must_use]
    pub fn has_pinned_build_hashes(&self) -> bool {
        self.build_hash_provenance() == BuildHashProvenance::Pinned
    }

    #[must_use]
    pub fn metadata_matches(&self, running: &Self) -> bool {
        if compare_component_hash(Some(&running.version), Some(&self.version))
            != ComponentUpdateDecision::Unchanged
        {
            return false;
        }
        let running_web =
            effective_web_assets_hash(Some(&running.web_assets_hash), &running.components);
        let incoming_web = effective_web_assets_hash(Some(&self.web_assets_hash), &self.components);
        if compare_component_hash(running_web, incoming_web) != ComponentUpdateDecision::Unchanged {
            return false;
        }
        if !running.components.iter().eq(self.components.iter()) {
            return false;
        }
        normalize_component_hash(running.runtime_env_sha256.as_deref())
            == normalize_component_hash(self.runtime_env_sha256.as_deref())
    }

    #[must_use]
    pub fn needs_executable_sha256_comparison(&self, running: &Self) -> bool {
        self.metadata_matches(running)
            && normalize_component_hash(running.executable_sha256.as_deref()).is_some()
    }

    #[must_use]
    pub fn compare_with_running(&self, running: &Self) -> HandoffIdentityDecision {
        if !self.metadata_matches(running) {
            return HandoffIdentityDecision::HandoffRequired;
        }
        let running_exe = normalize_component_hash(running.executable_sha256.as_deref());
        let incoming_exe = normalize_component_hash(self.executable_sha256.as_deref());
        match (self.build_hash_provenance(), running_exe, incoming_exe) {
            (_, Some(running_sha), Some(incoming_sha)) if running_sha == incoming_sha => {
                HandoffIdentityDecision::SkipSameBuild
            }
            (BuildHashProvenance::Pinned, None, _) => HandoffIdentityDecision::SkipSameBuild,
            _ => HandoffIdentityDecision::HandoffRequired,
        }
    }
}

pub fn hash_file_sha256(path: &Path) -> io::Result<String> {
    let file = File::open(path)?;
    hash_reader_sha256(file)
}

pub fn current_executable_sha256() -> io::Result<String> {
    if let Ok(file) = File::open(CURRENT_EXE_PROC_PATH) {
        hash_reader_sha256(file)
    } else {
        let path = env::current_exe()?;
        hash_file_sha256(&path)
    }
}

fn hash_reader_sha256(reader: impl Read) -> io::Result<String> {
    let mut buffered = BufReader::new(reader);
    let mut hasher = Sha256::new();
    loop {
        let chunk = buffered.fill_buf()?;
        if chunk.is_empty() {
            break;
        }
        let consumed = chunk.len();
        hasher.update(chunk);
        buffered.consume(consumed);
    }
    Ok(encode_hex(&hasher.finalize()))
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(char::from(HEX_DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(HEX_DIGITS[usize::from(byte & 0x0f)]));
    }
    out
}
