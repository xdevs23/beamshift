// SPDX-License-Identifier: AGPL-3.0-only

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::env;
use std::error::Error;
use std::ffi::OsStr;
use std::fs;

use beamshift_contracts::{ComponentKind, ComponentVersions};
use uuid::Uuid;

use crate::build_info::{
    BuildHashProvenance, HandoffIdentityDecision, RUNTIME_ENV_KEYS, ServerBuildIdentity,
    current_executable_sha256, hash_file_sha256, hash_runtime_env, is_pinned_component_hash,
};

const TEST_RUNTIME_ENV_HASH: &str =
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn pinned_identity(
    executable_sha256: Option<&str>,
    runtime_env_sha256: Option<&str>,
) -> ServerBuildIdentity {
    ServerBuildIdentity {
        version: String::from("0.1.0"),
        web_assets_hash: String::from("a1b2c3d4e5f60708"),
        components: ComponentVersions::new()
            .with_known(ComponentKind::WebAssets, "a1b2c3d4e5f60708")
            .with_known(ComponentKind::Server, "1111222233334444")
            .with_known(ComponentKind::Daemon, "5555666677778888")
            .with_known(ComponentKind::Agentd, "9999aaaabbbbcccc"),
        executable_sha256: executable_sha256.map(ToOwned::to_owned),
        runtime_env_sha256: runtime_env_sha256.map(ToOwned::to_owned),
    }
}

fn dev_identity(
    executable_sha256: Option<&str>,
    runtime_env_sha256: Option<&str>,
) -> ServerBuildIdentity {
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
        runtime_env_sha256: runtime_env_sha256.map(ToOwned::to_owned),
    }
}

#[test]
fn pinned_component_hash_rejects_dev_and_placeholder_values() {
    assert_eq!(
        BuildHashProvenance::from_component_hash("a1b2c3d4e5f60708"),
        BuildHashProvenance::Pinned
    );
    assert!(is_pinned_component_hash("a1b2c3d4e5f60708"));
    assert!(is_pinned_component_hash("srv-release-1"));
    assert_eq!(
        BuildHashProvenance::from_component_hash("dev-server-0.1.0-debug"),
        BuildHashProvenance::Unpinned
    );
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
fn runtime_env_hash_is_deterministic_and_sensitive_to_every_wrapper_key() {
    assert!(RUNTIME_ENV_KEYS.windows(2).all(|pair| pair[0] < pair[1]));

    let baseline = hash_runtime_env(|_| None);
    assert_eq!(baseline.len(), 64);
    assert_eq!(
        baseline,
        hash_runtime_env(|_| Some(Cow::Borrowed(OsStr::new(""))))
    );

    let mut env_map = BTreeMap::new();
    for &key in RUNTIME_ENV_KEYS {
        drop(env_map.insert(key, format!("/nix/store/v1-{key}")));
    }
    let full_v1 = hash_runtime_env(|key| env_map.get(key).map(|v| Cow::Borrowed(OsStr::new(v))));
    assert_ne!(full_v1, baseline);

    let mut env_with_unrelated = env_map.clone();
    drop(env_with_unrelated.insert("UNRELATED_CALLER_VAR", String::from("should-not-affect")));
    assert_eq!(
        full_v1,
        hash_runtime_env(|key| {
            env_with_unrelated
                .get(key)
                .map(|v| Cow::Borrowed(OsStr::new(v)))
        })
    );

    for &key in RUNTIME_ENV_KEYS {
        let mut modified = env_map.clone();
        drop(modified.insert(key, format!("/nix/store/v2-{key}")));
        let changed = hash_runtime_env(|k| modified.get(k).map(|v| Cow::Borrowed(OsStr::new(v))));
        assert_ne!(
            changed, full_v1,
            "changing {key} must alter runtime_env_sha256"
        );

        let mut removed = env_map.clone();
        drop(removed.remove(key));
        let without = hash_runtime_env(|k| removed.get(k).map(|v| Cow::Borrowed(OsStr::new(v))));
        assert_ne!(
            without, full_v1,
            "removing {key} must alter runtime_env_sha256"
        );
    }

    let only_one = hash_runtime_env(|key| {
        (key == "BEAMSHIFT_AGENTIC_VM_FLAKE").then(|| Cow::Borrowed(OsStr::new("/nix/store/a")))
    });
    assert_ne!(only_one, baseline);
}

#[test]
fn same_pinned_build_skips_handoff_even_without_running_executable_hash() {
    let running_with_sha = pinned_identity(Some("sha-aaa"), Some(TEST_RUNTIME_ENV_HASH));
    let incoming_with_sha = pinned_identity(Some("sha-aaa"), Some(TEST_RUNTIME_ENV_HASH));
    assert!(incoming_with_sha.has_pinned_build_hashes());
    assert_eq!(
        incoming_with_sha.compare_with_running(&running_with_sha),
        HandoffIdentityDecision::SkipSameBuild
    );

    let running_without_exe = pinned_identity(None, Some(TEST_RUNTIME_ENV_HASH));
    assert!(!incoming_with_sha.needs_executable_sha256_comparison(&running_without_exe));
    assert_eq!(
        incoming_with_sha.compare_with_running(&running_without_exe),
        HandoffIdentityDecision::SkipSameBuild
    );

    let incoming_without_sha = pinned_identity(None, Some(TEST_RUNTIME_ENV_HASH));
    assert_eq!(
        incoming_without_sha.compare_with_running(&running_without_exe),
        HandoffIdentityDecision::SkipSameBuild
    );
    assert_eq!(
        incoming_without_sha.compare_with_running(&running_with_sha),
        HandoffIdentityDecision::HandoffRequired
    );
}

#[test]
fn changed_runtime_env_or_missing_running_runtime_env_requires_handoff() {
    let running_pinned = pinned_identity(Some("sha-aaa"), Some(TEST_RUNTIME_ENV_HASH));
    let changed_env = pinned_identity(
        Some("sha-aaa"),
        Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
    );
    assert!(!changed_env.needs_executable_sha256_comparison(&running_pinned));
    assert_eq!(
        changed_env.compare_with_running(&running_pinned),
        HandoffIdentityDecision::HandoffRequired
    );

    let older_server_without_env = pinned_identity(Some("sha-aaa"), None);
    let incoming_with_env = pinned_identity(Some("sha-aaa"), Some(TEST_RUNTIME_ENV_HASH));
    assert!(!incoming_with_env.needs_executable_sha256_comparison(&older_server_without_env));
    assert_eq!(
        incoming_with_env.compare_with_running(&older_server_without_env),
        HandoffIdentityDecision::HandoffRequired
    );

    let running_dev = dev_identity(Some("sha-dev-1"), Some(TEST_RUNTIME_ENV_HASH));
    let changed_dev_env = dev_identity(
        Some("sha-dev-1"),
        Some("cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"),
    );
    assert_eq!(
        changed_dev_env.compare_with_running(&running_dev),
        HandoffIdentityDecision::HandoffRequired
    );
}

#[test]
fn changed_version_web_assets_or_component_hash_requires_handoff() {
    let running = pinned_identity(Some("sha-aaa"), Some(TEST_RUNTIME_ENV_HASH));

    let mut changed_version = pinned_identity(Some("sha-aaa"), Some(TEST_RUNTIME_ENV_HASH));
    changed_version.version = String::from("0.2.0");
    assert_eq!(
        changed_version.compare_with_running(&running),
        HandoffIdentityDecision::HandoffRequired
    );

    let mut changed_web_assets = pinned_identity(Some("sha-aaa"), Some(TEST_RUNTIME_ENV_HASH));
    changed_web_assets.web_assets_hash = String::from("deadbeef00001111");
    changed_web_assets
        .components
        .set_known(ComponentKind::WebAssets, "deadbeef00001111");
    assert_eq!(
        changed_web_assets.compare_with_running(&running),
        HandoffIdentityDecision::HandoffRequired
    );

    let mut changed_web_assets_field_only =
        pinned_identity(Some("sha-aaa"), Some(TEST_RUNTIME_ENV_HASH));
    changed_web_assets_field_only.web_assets_hash = String::from("deadbeef00001111");
    assert_eq!(
        changed_web_assets_field_only.compare_with_running(&running),
        HandoffIdentityDecision::HandoffRequired
    );

    let mut changed_server = pinned_identity(Some("sha-aaa"), Some(TEST_RUNTIME_ENV_HASH));
    changed_server
        .components
        .set_known(ComponentKind::Server, "ffff222233334444");
    assert_eq!(
        changed_server.compare_with_running(&running),
        HandoffIdentityDecision::HandoffRequired
    );

    let mut changed_daemon = pinned_identity(Some("sha-aaa"), Some(TEST_RUNTIME_ENV_HASH));
    changed_daemon
        .components
        .set_known(ComponentKind::Daemon, "ffff666677778888");
    assert_eq!(
        changed_daemon.compare_with_running(&running),
        HandoffIdentityDecision::HandoffRequired
    );

    let mut changed_agentd = pinned_identity(Some("sha-aaa"), Some(TEST_RUNTIME_ENV_HASH));
    changed_agentd
        .components
        .set_known(ComponentKind::Agentd, "ffffaaaabbbbcccc");
    assert_eq!(
        changed_agentd.compare_with_running(&running),
        HandoffIdentityDecision::HandoffRequired
    );

    let changed_exe_bytes = pinned_identity(Some("sha-bbb"), Some(TEST_RUNTIME_ENV_HASH));
    assert_eq!(
        changed_exe_bytes.compare_with_running(&running),
        HandoffIdentityDecision::HandoffRequired
    );
}

#[test]
fn unpinned_dev_build_uses_executable_sha256_and_fails_safe_when_missing() {
    let running = dev_identity(Some("sha-dev-1"), Some(TEST_RUNTIME_ENV_HASH));
    let incoming_same = dev_identity(Some("sha-dev-1"), Some(TEST_RUNTIME_ENV_HASH));
    assert!(!incoming_same.has_pinned_build_hashes());
    assert!(incoming_same.needs_executable_sha256_comparison(&running));
    assert_eq!(
        incoming_same.compare_with_running(&running),
        HandoffIdentityDecision::SkipSameBuild
    );

    let incoming_rebuilt = dev_identity(Some("sha-dev-2"), Some(TEST_RUNTIME_ENV_HASH));
    assert_eq!(
        incoming_rebuilt.compare_with_running(&running),
        HandoffIdentityDecision::HandoffRequired
    );

    let running_without_sha = dev_identity(None, Some(TEST_RUNTIME_ENV_HASH));
    assert_eq!(
        incoming_same.compare_with_running(&running_without_sha),
        HandoffIdentityDecision::HandoffRequired
    );

    let incoming_without_sha = dev_identity(None, Some(TEST_RUNTIME_ENV_HASH));
    assert_eq!(
        incoming_without_sha.compare_with_running(&running),
        HandoffIdentityDecision::HandoffRequired
    );

    let mut incoming_diff_web = dev_identity(Some("sha-dev-1"), Some(TEST_RUNTIME_ENV_HASH));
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
        runtime_env_sha256: Some(String::from(TEST_RUNTIME_ENV_HASH)),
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
