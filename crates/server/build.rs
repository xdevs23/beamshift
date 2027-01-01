// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

use std::env;
use std::error::Error;
use std::fmt::{self, Write as _};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use sha2::{Digest, Sha256};

const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";
const GENERATED_MODULE_NAME: &str = "embedded_web_assets.rs";
const GENERATED_BAKED_PATHS_NAME: &str = "baked_paths_gen.rs";
const VERSIONED_INDEX_NAME: &str = "index.versioned.html";
const INDEX_FILE_NAME: &str = "index.html";
const STYLE_FILE_NAME: &str = "style.css";
const JS_FILE_NAME: &str = "beamshift_web.js";
const WASM_FILE_NAME: &str = "beamshift_web_bg.wasm";
const LUCIDE_SPRITE_FILE_NAME: &str = "lucide-sprite.svg";
const LUCIDE_LICENSE_FILE_NAME: &str = "lucide-LICENSE";
const VOICE_WORKLET_REL_PATH: &str = "src/voice_worklet.js";

const DIST_ASSETS: &[(&str, &str)] = &[
    ("STYLE_CSS", STYLE_FILE_NAME),
    ("WASM_JS", JS_FILE_NAME),
    ("WASM_BG", WASM_FILE_NAME),
    ("LUCIDE_SPRITE", LUCIDE_SPRITE_FILE_NAME),
    ("LUCIDE_LICENSE", LUCIDE_LICENSE_FILE_NAME),
];

const BAKED_PATH_VARS: &[(&str, &str)] = &[
    ("VM_FLAKE", "BEAMSHIFT_BAKED_VM_FLAKE"),
    ("VM_FLAKE_ATTR", "BEAMSHIFT_BAKED_VM_FLAKE_ATTR"),
    ("VM_ATTACH", "BEAMSHIFT_BAKED_VM_ATTACH"),
    ("VM_MANAGER", "BEAMSHIFT_BAKED_VM_MANAGER"),
    ("GIT_BIN", "BEAMSHIFT_BAKED_GIT_BIN"),
    ("FONTS_DIR", "BEAMSHIFT_BAKED_FONTS_DIR"),
    ("HARNESS_MANIFEST", "BEAMSHIFT_BAKED_HARNESS_MANIFEST"),
    ("CHROMIUM_BIN", "BEAMSHIFT_BAKED_CHROMIUM_BIN"),
];

#[derive(Debug)]
enum WebAssetsBuildError {
    CurrentDir(io::Error),
    MissingAssets {
        dist_dir: PathBuf,
        missing: Vec<PathBuf>,
    },
    ReadAsset {
        path: PathBuf,
        source: io::Error,
    },
    DecodeIndexHtml {
        path: PathBuf,
        source: std::string::FromUtf8Error,
    },
    MissingAssetReference {
        path: PathBuf,
        reference: &'static str,
    },
    MissingOutDir(env::VarError),
    NonUtf8Path(PathBuf),
    WriteOutput {
        path: PathBuf,
        source: io::Error,
    },
    FormatModule(fmt::Error),
}

impl fmt::Display for WebAssetsBuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CurrentDir(_) => write!(f, "cannot determine current working directory"),
            Self::MissingAssets { dist_dir, missing } => write!(
                f,
                "beamshift-web assets are missing from {}: {missing:?}",
                dist_dir.display()
            ),
            Self::ReadAsset { path, .. } => write!(f, "cannot read {}", path.display()),
            Self::DecodeIndexHtml { path, .. } => {
                write!(f, "index html is not valid utf-8: {}", path.display())
            }
            Self::MissingAssetReference { path, reference } => write!(
                f,
                "{} is missing expected asset reference {reference}",
                path.display()
            ),
            Self::MissingOutDir(_) => write!(f, "cargo did not set OUT_DIR"),
            Self::NonUtf8Path(path) => write!(f, "non-utf-8 asset path: {}", path.display()),
            Self::WriteOutput { path, .. } => write!(f, "cannot write {}", path.display()),
            Self::FormatModule(_) => write!(f, "cannot format generated asset module"),
        }
    }
}

impl Error for WebAssetsBuildError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::CurrentDir(source)
            | Self::ReadAsset { source, .. }
            | Self::WriteOutput { source, .. } => Some(source),
            Self::DecodeIndexHtml { source, .. } => Some(source),
            Self::MissingOutDir(source) => Some(source),
            Self::FormatModule(source) => Some(source),
            Self::MissingAssets { .. }
            | Self::MissingAssetReference { .. }
            | Self::NonUtf8Path(_) => None,
        }
    }
}

struct PreparedAsset {
    const_name: &'static str,
    raw_path: PathBuf,
    brotli_path: Option<PathBuf>,
    gzip_path: Option<PathBuf>,
    hash: String,
}

fn short_sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(16);
    for byte in &digest[..8] {
        out.push(char::from(HEX_DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(HEX_DIGITS[usize::from(byte & 0x0f)]));
    }
    out
}

fn with_added_extension(path: &Path, extension: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(extension);
    PathBuf::from(os)
}

fn resolve_absolute(path: PathBuf) -> Result<PathBuf, WebAssetsBuildError> {
    if path.is_absolute() {
        Ok(path)
    } else {
        env::current_dir()
            .map(|cwd| cwd.join(&path))
            .map_err(WebAssetsBuildError::CurrentDir)
    }
}

fn utf8_path(path: &Path) -> Result<&str, WebAssetsBuildError> {
    path.to_str()
        .ok_or_else(|| WebAssetsBuildError::NonUtf8Path(path.to_path_buf()))
}

fn read_bytes(path: &Path) -> Result<Vec<u8>, WebAssetsBuildError> {
    fs::read(path).map_err(|source| WebAssetsBuildError::ReadAsset {
        path: path.to_path_buf(),
        source,
    })
}

fn file_modified(path: &Path) -> Result<SystemTime, WebAssetsBuildError> {
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .map_err(|source| WebAssetsBuildError::ReadAsset {
            path: path.to_path_buf(),
            source,
        })
}

fn optional_encoded_path(
    raw_path: &Path,
    raw_modified: SystemTime,
    extension: &str,
) -> Result<Option<PathBuf>, WebAssetsBuildError> {
    let candidate = with_added_extension(raw_path, extension);
    println!("cargo:rerun-if-changed={}", candidate.display());
    let metadata = match fs::metadata(&candidate) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(WebAssetsBuildError::ReadAsset {
                path: candidate,
                source,
            });
        }
    };
    if !metadata.is_file() {
        return Ok(None);
    }
    let encoded_modified =
        metadata
            .modified()
            .map_err(|source| WebAssetsBuildError::ReadAsset {
                path: candidate.clone(),
                source,
            })?;
    Ok((encoded_modified >= raw_modified).then_some(candidate))
}

fn emit_asset_const(out: &mut String, asset: &PreparedAsset) -> Result<(), WebAssetsBuildError> {
    let raw = utf8_path(&asset.raw_path)?;
    let etag = format!("\"{}\"", asset.hash);
    writeln!(
        out,
        "pub const {}: EmbeddedAsset = EmbeddedAsset {{",
        asset.const_name
    )
    .map_err(WebAssetsBuildError::FormatModule)?;
    writeln!(out, "    raw: include_bytes!({raw:?}),")
        .map_err(WebAssetsBuildError::FormatModule)?;
    match asset.brotli_path.as_deref() {
        Some(path) => {
            let path_str = utf8_path(path)?;
            let etag_br = format!("\"{}-br\"", asset.hash);
            writeln!(
                out,
                "    brotli: Some(super::EncodedVariant {{ body: include_bytes!({path_str:?}), etag: {etag_br:?} }}),"
            )
            .map_err(WebAssetsBuildError::FormatModule)?;
        }
        None => {
            writeln!(out, "    brotli: None,").map_err(WebAssetsBuildError::FormatModule)?;
        }
    }
    match asset.gzip_path.as_deref() {
        Some(path) => {
            let path_str = utf8_path(path)?;
            let etag_gz = format!("\"{}-gz\"", asset.hash);
            writeln!(
                out,
                "    gzip: Some(super::EncodedVariant {{ body: include_bytes!({path_str:?}), etag: {etag_gz:?} }}),"
            )
            .map_err(WebAssetsBuildError::FormatModule)?;
        }
        None => {
            writeln!(out, "    gzip: None,").map_err(WebAssetsBuildError::FormatModule)?;
        }
    }
    writeln!(out, "    hash: {:?},", asset.hash).map_err(WebAssetsBuildError::FormatModule)?;
    writeln!(out, "    etag: {etag:?},").map_err(WebAssetsBuildError::FormatModule)?;
    writeln!(out, "}};").map_err(WebAssetsBuildError::FormatModule)?;
    Ok(())
}

fn rewrite_index_html(
    raw_index_html: &str,
    index_path: &Path,
    style_hash: &str,
    js_hash: &str,
    wasm_hash: &str,
) -> Result<String, WebAssetsBuildError> {
    let mut rewritten = raw_index_html.to_owned();
    for (reference, hash) in [
        ("/assets/style.css", style_hash),
        ("/assets/beamshift_web.js", js_hash),
        ("/assets/beamshift_web_bg.wasm", wasm_hash),
    ] {
        let quoted = format!("\"{reference}\"");
        if !rewritten.contains(&quoted) {
            return Err(WebAssetsBuildError::MissingAssetReference {
                path: index_path.to_path_buf(),
                reference,
            });
        }
        rewritten = rewritten.replace(&quoted, &format!("\"{reference}?v={hash}\""));
    }
    Ok(rewritten)
}

fn prepare_versioned_index(
    index_path: &Path,
    out_dir: &Path,
    style_hash: &str,
    js_hash: &str,
    wasm_hash: &str,
) -> Result<PreparedAsset, WebAssetsBuildError> {
    let raw_index_bytes = read_bytes(index_path)?;
    let raw_index_html = String::from_utf8(raw_index_bytes).map_err(|source| {
        WebAssetsBuildError::DecodeIndexHtml {
            path: index_path.to_path_buf(),
            source,
        }
    })?;
    let versioned_index_html =
        rewrite_index_html(&raw_index_html, index_path, style_hash, js_hash, wasm_hash)?;
    let versioned_index_path = out_dir.join(VERSIONED_INDEX_NAME);
    fs::write(&versioned_index_path, versioned_index_html.as_bytes()).map_err(|source| {
        WebAssetsBuildError::WriteOutput {
            path: versioned_index_path.clone(),
            source,
        }
    })?;
    Ok(PreparedAsset {
        const_name: "INDEX_HTML",
        raw_path: versioned_index_path,
        brotli_path: None,
        gzip_path: None,
        hash: short_sha256_hex(versioned_index_html.as_bytes()),
    })
}

fn verify_required_assets(dist_dir: &Path, index_path: &Path) -> Result<(), WebAssetsBuildError> {
    let mut missing = Vec::new();
    println!("cargo:rerun-if-changed={}", index_path.display());
    if !index_path.is_file() {
        missing.push(index_path.to_path_buf());
    }
    for &(_, file_name) in DIST_ASSETS {
        let asset_path = dist_dir.join(file_name);
        println!("cargo:rerun-if-changed={}", asset_path.display());
        if !asset_path.is_file() {
            missing.push(asset_path);
        }
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(WebAssetsBuildError::MissingAssets {
            dist_dir: dist_dir.to_path_buf(),
            missing,
        })
    }
}

fn combined_web_assets_hash(prepared: &[PreparedAsset]) -> String {
    let mut hasher = Sha256::new();
    for (const_name, canonical_name) in [
        ("INDEX_HTML", INDEX_FILE_NAME),
        ("STYLE_CSS", STYLE_FILE_NAME),
        ("WASM_JS", JS_FILE_NAME),
        ("WASM_BG", WASM_FILE_NAME),
        ("LUCIDE_SPRITE", LUCIDE_SPRITE_FILE_NAME),
        ("LUCIDE_LICENSE", LUCIDE_LICENSE_FILE_NAME),
        ("VOICE_WORKLET_JS", "voice_worklet.js"),
    ] {
        if let Some(asset) = prepared.iter().find(|item| item.const_name == const_name) {
            hasher.update(canonical_name.as_bytes());
            hasher.update(b":");
            hasher.update(asset.hash.as_bytes());
            hasher.update(b"\n");
        }
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(16);
    for byte in &digest[..8] {
        out.push(char::from(HEX_DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(HEX_DIGITS[usize::from(byte & 0x0f)]));
    }
    out
}

fn resolve_component_hash(env_var: &str, fallback: &str) -> String {
    if let Ok(value) = env::var(env_var) {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    fallback.to_owned()
}

fn write_baked_paths_module(out_dir: &Path) -> Result<(), WebAssetsBuildError> {
    let mut generated = String::new();
    for &(const_name, env_var) in BAKED_PATH_VARS {
        println!("cargo:rerun-if-env-changed={env_var}");
        let value = env::var(env_var)
            .ok()
            .map(|raw| raw.trim().to_owned())
            .filter(|trimmed| !trimmed.is_empty());
        writeln!(
            &mut generated,
            "pub const {const_name}: Option<&str> = {value:?};"
        )
        .map_err(WebAssetsBuildError::FormatModule)?;
    }
    let path = out_dir.join(GENERATED_BAKED_PATHS_NAME);
    fs::write(&path, generated).map_err(|source| WebAssetsBuildError::WriteOutput { path, source })
}

fn main() -> Result<(), WebAssetsBuildError> {
    println!("cargo:rerun-if-env-changed=BEAMSHIFT_WEB_DIST");
    println!("cargo:rerun-if-env-changed=BEAMSHIFT_SERVER_BUILD_HASH");
    println!("cargo:rerun-if-env-changed=BEAMSHIFT_DAEMON_BUILD_HASH");
    println!("cargo:rerun-if-env-changed=BEAMSHIFT_AGENTD_BUILD_HASH");

    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let dist_dir = resolve_absolute(
        env::var_os("BEAMSHIFT_WEB_DIST")
            .map_or_else(|| manifest_dir.join("../web/dist"), PathBuf::from),
    )?;
    let out_dir = resolve_absolute(PathBuf::from(
        env::var("OUT_DIR").map_err(WebAssetsBuildError::MissingOutDir)?,
    ))?;

    let index_path = dist_dir.join(INDEX_FILE_NAME);
    verify_required_assets(&dist_dir, &index_path)?;

    let mut prepared = Vec::with_capacity(DIST_ASSETS.len() + 2);
    let mut style_hash = String::new();
    let mut js_hash = String::new();
    let mut wasm_hash = String::new();

    for &(const_name, file_name) in DIST_ASSETS {
        let raw_path = dist_dir.join(file_name);
        let raw_bytes = read_bytes(&raw_path)?;
        let raw_modified = file_modified(&raw_path)?;
        let hash = short_sha256_hex(&raw_bytes);
        match file_name {
            STYLE_FILE_NAME => style_hash.clone_from(&hash),
            JS_FILE_NAME => js_hash.clone_from(&hash),
            WASM_FILE_NAME => wasm_hash.clone_from(&hash),
            _ => {}
        }
        let brotli_path = optional_encoded_path(&raw_path, raw_modified, ".br")?;
        let gzip_path = optional_encoded_path(&raw_path, raw_modified, ".gz")?;
        prepared.push(PreparedAsset {
            const_name,
            raw_path,
            brotli_path,
            gzip_path,
            hash,
        });
    }

    prepared.push(prepare_versioned_index(
        &index_path,
        &out_dir,
        &style_hash,
        &js_hash,
        &wasm_hash,
    )?);

    let voice_worklet_path = manifest_dir.join(VOICE_WORKLET_REL_PATH);
    println!("cargo:rerun-if-changed={}", voice_worklet_path.display());
    let voice_worklet_bytes = read_bytes(&voice_worklet_path)?;
    prepared.push(PreparedAsset {
        const_name: "VOICE_WORKLET_JS",
        raw_path: voice_worklet_path,
        brotli_path: None,
        gzip_path: None,
        hash: short_sha256_hex(&voice_worklet_bytes),
    });

    let web_assets_hash = combined_web_assets_hash(&prepared);
    let version = env!("CARGO_PKG_VERSION");
    let profile = env::var("PROFILE").unwrap_or_else(|_| String::from("unknown"));
    let target = env::var("TARGET").unwrap_or_else(|_| String::from("unknown"));
    let server_build_hash = resolve_component_hash(
        "BEAMSHIFT_SERVER_BUILD_HASH",
        &format!("dev-server-{version}-{profile}-{target}-{web_assets_hash}"),
    );
    let daemon_build_hash = resolve_component_hash(
        "BEAMSHIFT_DAEMON_BUILD_HASH",
        &format!("dev-daemon-{version}-{profile}-{target}"),
    );
    let agentd_build_hash = resolve_component_hash(
        "BEAMSHIFT_AGENTD_BUILD_HASH",
        &format!("dev-agentd-{version}-{profile}-{target}"),
    );

    println!("cargo:rustc-env=BEAMSHIFT_WEB_ASSETS_HASH={web_assets_hash}");
    println!("cargo:rustc-env=BEAMSHIFT_SERVER_BUILD_HASH={server_build_hash}");
    println!("cargo:rustc-env=BEAMSHIFT_DAEMON_BUILD_HASH={daemon_build_hash}");
    println!("cargo:rustc-env=BEAMSHIFT_AGENTD_BUILD_HASH={agentd_build_hash}");

    let mut generated = String::new();
    writeln!(
        &mut generated,
        "pub const WEB_ASSETS_HASH: &str = {web_assets_hash:?};"
    )
    .map_err(WebAssetsBuildError::FormatModule)?;
    for asset in &prepared {
        emit_asset_const(&mut generated, asset)?;
    }

    let generated_path = out_dir.join(GENERATED_MODULE_NAME);
    fs::write(&generated_path, generated).map_err(|source| WebAssetsBuildError::WriteOutput {
        path: generated_path,
        source,
    })?;
    write_baked_paths_module(&out_dir)
}
