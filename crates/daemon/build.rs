// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

use std::env;

fn resolve_component_hash(env_var: &str, component: &str) -> String {
    if let Ok(value) = env::var(env_var) {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    let version = env!("CARGO_PKG_VERSION");
    let profile = env::var("PROFILE").unwrap_or_else(|_| String::from("unknown"));
    let target = env::var("TARGET").unwrap_or_else(|_| String::from("unknown"));
    format!("dev-{component}-{version}-{profile}-{target}")
}

fn main() {
    println!("cargo:rerun-if-env-changed=BEAMSHIFT_DAEMON_BUILD_HASH");
    let hash = resolve_component_hash("BEAMSHIFT_DAEMON_BUILD_HASH", "daemon");
    println!("cargo:rustc-env=BEAMSHIFT_DAEMON_BUILD_HASH={hash}");
}
