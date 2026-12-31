// SPDX-License-Identifier: AGPL-3.0-only

use std::env;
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

#[must_use]
pub fn is_pinned_component_hash(hash: &str) -> bool {
    let Some(trimmed) = normalize_component_hash(Some(hash)) else {
        return false;
    };
    let lower = trimmed.to_ascii_lowercase();
    !lower.starts_with("dev-") && !UNPINNED_PLACEHOLDER_HASHES.contains(&lower.as_str())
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
}

impl ServerBuildIdentity {
    #[must_use]
    pub fn current_metadata() -> Self {
        Self {
            version: SERVER_VERSION.to_owned(),
            web_assets_hash: WEB_ASSETS_HASH.to_owned(),
            components: component_versions(),
            executable_sha256: None,
        }
    }

    #[must_use]
    pub fn with_executable_sha256(mut self, executable_sha256: Option<String>) -> Self {
        self.executable_sha256 = executable_sha256;
        self
    }

    #[must_use]
    pub fn has_pinned_build_hashes(&self) -> bool {
        self.components
            .get_known(ComponentKind::Server)
            .is_some_and(is_pinned_component_hash)
            && self
                .components
                .iter()
                .all(|(_, hash)| is_pinned_component_hash(hash))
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
        running.components.iter().eq(self.components.iter())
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
        let exe_decision = compare_component_hash(
            running.executable_sha256.as_deref(),
            self.executable_sha256.as_deref(),
        );
        if self.has_pinned_build_hashes() {
            match exe_decision {
                ComponentUpdateDecision::Unchanged | ComponentUpdateDecision::Missing => {
                    HandoffIdentityDecision::SkipSameBuild
                }
                ComponentUpdateDecision::UpdateRequired => HandoffIdentityDecision::HandoffRequired,
            }
        } else {
            match exe_decision {
                ComponentUpdateDecision::Unchanged => HandoffIdentityDecision::SkipSameBuild,
                ComponentUpdateDecision::UpdateRequired | ComponentUpdateDecision::Missing => {
                    HandoffIdentityDecision::HandoffRequired
                }
            }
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

#[cfg(test)]
mod tests {
    use std::env;
    use std::error::Error;
    use std::fs;

    use beamshift_contracts::{ComponentKind, ComponentVersions};
    use uuid::Uuid;

    use super::{
        HandoffIdentityDecision, ServerBuildIdentity, current_executable_sha256, hash_file_sha256,
        is_pinned_component_hash,
    };

    fn pinned_identity(executable_sha256: Option<&str>) -> ServerBuildIdentity {
        ServerBuildIdentity {
            version: String::from("0.1.0"),
            web_assets_hash: String::from("a1b2c3d4e5f60708"),
            components: ComponentVersions::new()
                .with_known(ComponentKind::WebAssets, "a1b2c3d4e5f60708")
                .with_known(ComponentKind::Server, "1111222233334444")
                .with_known(ComponentKind::Daemon, "5555666677778888")
                .with_known(ComponentKind::Agentd, "9999aaaabbbbcccc"),
            executable_sha256: executable_sha256.map(ToOwned::to_owned),
        }
    }

    fn dev_identity(executable_sha256: Option<&str>) -> ServerBuildIdentity {
        ServerBuildIdentity {
            version: String::from("0.1.0"),
            web_assets_hash: String::from("a1b2c3d4e5f60708"),
            components: ComponentVersions::new()
                .with_known(ComponentKind::WebAssets, "a1b2c3d4e5f60708")
                .with_known(
                    ComponentKind::Server,
                    "dev-server-0.1.0-debug-x86_64-a1b2c3d4e5f60708",
                )
                .with_known(ComponentKind::Daemon, "dev-daemon-0.1.0-debug-x86_64")
                .with_known(ComponentKind::Agentd, "dev-agentd-0.1.0-debug-x86_64"),
            executable_sha256: executable_sha256.map(ToOwned::to_owned),
        }
    }

    #[test]
    fn pinned_component_hash_rejects_dev_and_placeholder_values() {
        assert!(is_pinned_component_hash("a1b2c3d4e5f60708"));
        assert!(is_pinned_component_hash("srv-release-1"));
        assert!(!is_pinned_component_hash(""));
        assert!(!is_pinned_component_hash("   "));
        assert!(!is_pinned_component_hash("dev"));
        assert!(!is_pinned_component_hash("DEV-server-0.1.0"));
        assert!(!is_pinned_component_hash("dev-server-0.1.0-debug"));
        assert!(!is_pinned_component_hash("unknown"));
        assert!(!is_pinned_component_hash("unpinned"));
        assert!(!is_pinned_component_hash("placeholder"));
    }

    #[test]
    fn same_pinned_build_skips_handoff_even_without_running_executable_hash() {
        let running_with_sha = pinned_identity(Some("sha-aaa"));
        let incoming_with_sha = pinned_identity(Some("sha-aaa"));
        assert!(incoming_with_sha.has_pinned_build_hashes());
        assert_eq!(
            incoming_with_sha.compare_with_running(&running_with_sha),
            HandoffIdentityDecision::SkipSameBuild
        );

        let running_legacy = pinned_identity(None);
        assert!(!incoming_with_sha.needs_executable_sha256_comparison(&running_legacy));
        assert_eq!(
            incoming_with_sha.compare_with_running(&running_legacy),
            HandoffIdentityDecision::SkipSameBuild
        );

        let incoming_without_sha = pinned_identity(None);
        assert_eq!(
            incoming_without_sha.compare_with_running(&running_legacy),
            HandoffIdentityDecision::SkipSameBuild
        );
    }

    #[test]
    fn changed_version_web_assets_or_component_hash_requires_handoff() {
        let running = pinned_identity(Some("sha-aaa"));

        let mut changed_version = pinned_identity(Some("sha-aaa"));
        changed_version.version = String::from("0.2.0");
        assert_eq!(
            changed_version.compare_with_running(&running),
            HandoffIdentityDecision::HandoffRequired
        );

        let mut changed_web_assets = pinned_identity(Some("sha-aaa"));
        changed_web_assets.web_assets_hash = String::from("deadbeef00001111");
        changed_web_assets
            .components
            .set_known(ComponentKind::WebAssets, "deadbeef00001111");
        assert_eq!(
            changed_web_assets.compare_with_running(&running),
            HandoffIdentityDecision::HandoffRequired
        );

        let mut changed_web_assets_field_only = pinned_identity(Some("sha-aaa"));
        changed_web_assets_field_only.web_assets_hash = String::from("deadbeef00001111");
        assert_eq!(
            changed_web_assets_field_only.compare_with_running(&running),
            HandoffIdentityDecision::HandoffRequired
        );

        let mut changed_server = pinned_identity(Some("sha-aaa"));
        changed_server
            .components
            .set_known(ComponentKind::Server, "ffff222233334444");
        assert_eq!(
            changed_server.compare_with_running(&running),
            HandoffIdentityDecision::HandoffRequired
        );

        let mut changed_daemon = pinned_identity(Some("sha-aaa"));
        changed_daemon
            .components
            .set_known(ComponentKind::Daemon, "ffff666677778888");
        assert_eq!(
            changed_daemon.compare_with_running(&running),
            HandoffIdentityDecision::HandoffRequired
        );

        let mut changed_agentd = pinned_identity(Some("sha-aaa"));
        changed_agentd
            .components
            .set_known(ComponentKind::Agentd, "ffffaaaabbbbcccc");
        assert_eq!(
            changed_agentd.compare_with_running(&running),
            HandoffIdentityDecision::HandoffRequired
        );

        let changed_exe_bytes = pinned_identity(Some("sha-bbb"));
        assert_eq!(
            changed_exe_bytes.compare_with_running(&running),
            HandoffIdentityDecision::HandoffRequired
        );
    }

    #[test]
    fn unpinned_dev_build_uses_executable_sha256_and_fails_safe_when_missing() {
        let running = dev_identity(Some("sha-dev-1"));
        let incoming_same = dev_identity(Some("sha-dev-1"));
        assert!(!incoming_same.has_pinned_build_hashes());
        assert!(incoming_same.needs_executable_sha256_comparison(&running));
        assert_eq!(
            incoming_same.compare_with_running(&running),
            HandoffIdentityDecision::SkipSameBuild
        );

        let incoming_rebuilt = dev_identity(Some("sha-dev-2"));
        assert_eq!(
            incoming_rebuilt.compare_with_running(&running),
            HandoffIdentityDecision::HandoffRequired
        );

        let running_without_sha = dev_identity(None);
        assert_eq!(
            incoming_same.compare_with_running(&running_without_sha),
            HandoffIdentityDecision::HandoffRequired
        );

        let incoming_without_sha = dev_identity(None);
        assert_eq!(
            incoming_without_sha.compare_with_running(&running),
            HandoffIdentityDecision::HandoffRequired
        );

        let mut incoming_diff_web = dev_identity(Some("sha-dev-1"));
        incoming_diff_web.web_assets_hash = String::from("0000111122223333");
        incoming_diff_web
            .components
            .set_known(ComponentKind::WebAssets, "0000111122223333");
        assert_eq!(
            incoming_diff_web.compare_with_running(&running),
            HandoffIdentityDecision::HandoffRequired
        );
    }

    #[test]
    fn absent_component_hashes_require_matching_executable_sha256() {
        let running = ServerBuildIdentity {
            version: String::from("0.1.0"),
            web_assets_hash: String::from("a1b2c3d4e5f60708"),
            components: ComponentVersions::new(),
            executable_sha256: Some(String::from("sha-bin-1")),
        };
        let same = ServerBuildIdentity {
            executable_sha256: Some(String::from("sha-bin-1")),
            ..running.clone()
        };
        let rebuilt = ServerBuildIdentity {
            executable_sha256: Some(String::from("sha-bin-2")),
            ..running.clone()
        };
        let missing_running = ServerBuildIdentity {
            executable_sha256: None,
            ..running.clone()
        };

        assert!(!same.has_pinned_build_hashes());
        assert_eq!(
            same.compare_with_running(&running),
            HandoffIdentityDecision::SkipSameBuild
        );
        assert_eq!(
            rebuilt.compare_with_running(&running),
            HandoffIdentityDecision::HandoffRequired
        );
        assert_eq!(
            same.compare_with_running(&missing_running),
            HandoffIdentityDecision::HandoffRequired
        );
    }

    #[test]
    fn file_and_current_executable_sha256_hash_real_bytes() -> Result<(), Box<dyn Error>> {
        let temp_path = env::temp_dir().join(format!("beamshift-sha-test-{}", Uuid::new_v4()));
        fs::write(&temp_path, b"")?;
        assert_eq!(
            hash_file_sha256(&temp_path)?,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );

        fs::write(&temp_path, b"abc")?;
        let first_hash = hash_file_sha256(&temp_path)?;
        assert_eq!(first_hash.len(), 64);
        assert_eq!(
            first_hash,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        fs::write(&temp_path, b"abcd")?;
        let second_hash = hash_file_sha256(&temp_path)?;
        assert_ne!(first_hash, second_hash);
        fs::remove_file(&temp_path)?;

        let exe_hash = current_executable_sha256()?;
        let exe_path = env::current_exe()?;
        assert_eq!(exe_hash.len(), 64);
        assert_eq!(exe_hash, hash_file_sha256(&exe_path)?);
        Ok(())
    }
}
