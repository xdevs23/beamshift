// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

use std::env;
use std::path::PathBuf;

const REQUIRED_ASSETS: &[(&str, &str)] = &[
    ("BEAMSHIFT_WEB_INDEX", "index.html"),
    ("BEAMSHIFT_WEB_STYLE", "style.css"),
    ("BEAMSHIFT_WEB_JS", "beamshift_web.js"),
    ("BEAMSHIFT_WEB_WASM", "beamshift_web_bg.wasm"),
    ("BEAMSHIFT_WEB_LUCIDE_SPRITE", "lucide-sprite.svg"),
    ("BEAMSHIFT_WEB_LUCIDE_LICENSE", "lucide-LICENSE"),
];

fn main() {
    println!("cargo:rerun-if-env-changed=BEAMSHIFT_WEB_DIST");

    let dist_dir = env::var_os("BEAMSHIFT_WEB_DIST").map_or_else(
        || {
            let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            manifest_dir.join("../web/dist")
        },
        PathBuf::from,
    );

    let mut missing = Vec::new();
    for (env_name, file_name) in REQUIRED_ASSETS {
        let asset_path = dist_dir.join(file_name);
        println!("cargo:rerun-if-changed={}", asset_path.display());
        if asset_path.is_file() {
            println!("cargo:rustc-env={env_name}={}", asset_path.display());
        } else {
            missing.push(asset_path);
        }
    }

    assert!(
        missing.is_empty(),
        "beamshift-web assets are missing from {}: {:?}. Build beamshift-web with wasm-bindgen first.",
        dist_dir.display(),
        missing
    );
}
