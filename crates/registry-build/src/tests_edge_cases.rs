// SPDX-License-Identifier: AGPL-3.0-only

use std::env;
use std::error::Error;
use std::ffi::OsString;
use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};

use crate::manifest::normalize_path;
use crate::tests::{TempWorkspace, TestError, create_local_crate};
use crate::{
    RegistryBuildError, ScanConfig, emit_to_out_dir_with, generate_registry_code,
    write_generated_registry,
};

#[test]
fn emits_cfg_guards_for_target_cfg_and_filters_concrete_target_triples() -> Result<(), TestError> {
    let ws = TempWorkspace::new("target-deps")?;
    create_local_crate(&ws, "crates/common", "beamshift-harness-common", true)?;
    create_local_crate(&ws, "crates/linux", "beamshift-harness-linux", true)?;
    create_local_crate(&ws, "crates/x86", "beamshift-harness-x86", true)?;
    create_local_crate(&ws, "crates/arm", "beamshift-harness-arm", true)?;

    ws.write(
        "crates/app/Cargo.toml",
        r#"[package]
name = "app"
version = "0.1.0"

[dependencies]
beamshift-harness-common = { path = "../common" }

[target.'cfg(target_os = "linux")'.dependencies]
beamshift-harness-linux = { path = "../linux" }

[target.x86_64-unknown-linux-gnu.dependencies]
beamshift-harness-x86 = { path = "../x86" }

[target.aarch64-apple-darwin.dependencies]
beamshift-harness-arm = { path = "../arm" }
"#,
    )?;

    let config = ScanConfig::new(ws.path("crates/app"), ["beamshift-harness-"])
        .target_triple("x86_64-unknown-linux-gnu");
    let generated = generate_registry_code(&config)?;

    let expected_source = "\
pub fn register_all() -> ::beamshift_registry::Registry {
    let mut registry = ::beamshift_registry::Registry::new();
    ::beamshift_harness_common::register::register(&mut registry);
    #[cfg(target_os = \"linux\")]
    ::beamshift_harness_linux::register::register(&mut registry);
    ::beamshift_harness_x86::register::register(&mut registry);
    registry
}
";
    assert_eq!(generated.source_code, expected_source);
    assert!(!generated.source_code.contains("beamshift_harness_arm"));
    Ok(())
}

#[test]
fn emits_feature_cfg_guards_for_optional_dependencies() -> Result<(), TestError> {
    let ws = TempWorkspace::new("optional-deps")?;
    create_local_crate(&ws, "crates/implicit", "beamshift-harness-implicit", true)?;
    create_local_crate(&ws, "crates/explicit", "beamshift-harness-explicit", true)?;
    create_local_crate(&ws, "crates/multi", "beamshift-harness-multi", true)?;

    ws.write(
        "crates/app/Cargo.toml",
        r#"[package]
name = "app"
version = "0.1.0"

[features]
single-feat = ["dep:beamshift-harness-explicit"]
weak-only = ["beamshift-harness-explicit?/extra"]
feat-a = ["dep:beamshift-harness-multi"]
feat-b = ["beamshift-harness-multi/sub"]

[dependencies]
beamshift-harness-implicit = { path = "../implicit", optional = true }
beamshift-harness-explicit = { path = "../explicit", optional = true }
beamshift-harness-multi = { path = "../multi", optional = true }
"#,
    )?;

    let generated = generate_registry_code(&ScanConfig::new(
        ws.path("crates/app"),
        ["beamshift-harness-"],
    ))?;

    let expected_source = "\
pub fn register_all() -> ::beamshift_registry::Registry {
    let mut registry = ::beamshift_registry::Registry::new();
    #[cfg(feature = \"single-feat\")]
    ::beamshift_harness_explicit::register::register(&mut registry);
    #[cfg(feature = \"beamshift-harness-implicit\")]
    ::beamshift_harness_implicit::register::register(&mut registry);
    #[cfg(any(feature = \"feat-a\", feature = \"feat-b\"))]
    ::beamshift_harness_multi::register::register(&mut registry);
    registry
}
";
    assert_eq!(generated.source_code, expected_source);
    Ok(())
}

#[test]
fn resolves_explicit_package_workspace_without_walking_ancestors() -> Result<(), TestError> {
    let ws = TempWorkspace::new("explicit-ws")?;
    ws.write("Cargo.toml", "[workspace\nmalformed-ancestor-ignored")?;
    ws.write(
        "real-ws/Cargo.toml",
        r#"[workspace]
members = ["../crates/app"]

[workspace.dependencies]
beamshift-harness-cc = { path = "../crates/harness-cc" }
"#,
    )?;
    create_local_crate(&ws, "crates/harness-cc", "beamshift-harness-cc", true)?;
    ws.write(
        "crates/app/Cargo.toml",
        r#"[package]
name = "app"
version = "0.1.0"
workspace = "../../real-ws"

[dependencies]
beamshift-harness-cc = { workspace = true }
"#,
    )?;

    let generated = generate_registry_code(&ScanConfig::new(
        ws.path("crates/app"),
        ["beamshift-harness-"],
    ))?;
    assert_eq!(generated.registrations.len(), 1);
    assert_eq!(
        generated.registrations[0].crate_ident,
        "beamshift_harness_cc"
    );
    assert!(
        generated
            .rerun_if_changed
            .contains(&ws.path("real-ws/Cargo.toml"))
    );

    ws.write(
        "not-a-ws/Cargo.toml",
        "[package]\nname = \"plain\"\nversion = \"0.1.0\"\n",
    )?;
    ws.write(
        "crates/bad/Cargo.toml",
        r#"[package]
name = "bad"
version = "0.1.0"
workspace = "../../not-a-ws"

[dependencies]
beamshift-harness-cc = { workspace = true }
"#,
    )?;
    assert!(matches!(
        generate_registry_code(&ScanConfig::new(
            ws.path("crates/bad"),
            ["beamshift-harness-"]
        )),
        Err(RegistryBuildError::WorkspaceNotFound { .. })
    ));
    Ok(())
}

#[test]
fn reports_invalid_idents_duplicate_idents_and_manifest_errors() -> Result<(), TestError> {
    let ws = TempWorkspace::new("errors")?;
    create_local_crate(&ws, "crates/kw", "type", true)?;
    create_local_crate(&ws, "crates/underscore", "_", true)?;
    create_local_crate(&ws, "crates/digit", "9crate", true)?;

    for (name, dep_key, rel_dir, expected_ident) in [
        ("app-kw", "type", "../kw", "type"),
        ("app-under", "_", "../underscore", "_"),
        ("app-digit", "9crate", "../digit", "9crate"),
    ] {
        ws.write(
            &format!("crates/{name}/Cargo.toml"),
            &format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n\n[dependencies]\n\"{dep_key}\" = {{ path = \"{rel_dir}\" }}\n"
            ),
        )?;
        let err = generate_registry_code(&ScanConfig::new(
            ws.path(&format!("crates/{name}")),
            ["beamshift-harness-"],
        ));
        assert!(matches!(
            err,
            Err(RegistryBuildError::InvalidCrateIdent {
                ref dependency,
                ref ident,
            }) if dependency == dep_key && ident == expected_ident
        ));
    }

    ws.write("crates/broken/Cargo.toml", "[dependencies\ninvalid")?;
    let parse_err =
        generate_registry_code(&ScanConfig::new(ws.path("crates/broken"), ["beamshift-"]));
    assert!(matches!(
        parse_err,
        Err(RegistryBuildError::ParseManifest { .. })
    ));
    if let Err(err) = parse_err {
        assert!(err.source().is_some());
    }

    let ws_missing = TempWorkspace::new("missing-ws-dep")?;
    ws_missing.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/app\"]\n\n[workspace.dependencies]\n",
    )?;
    ws_missing.write(
        "crates/app/Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nbeamshift-harness-missing = { workspace = true }\n",
    )?;
    assert!(matches!(
        generate_registry_code(&ScanConfig::new(
            ws_missing.path("crates/app"),
            ["beamshift-harness-"],
        )),
        Err(RegistryBuildError::MissingWorkspaceDependency { ref dependency, .. })
            if dependency == "beamshift-harness-missing"
    ));

    let ws_dup = TempWorkspace::new("dup-ident")?;
    create_local_crate(&ws_dup, "crates/a", "foo-bar", true)?;
    create_local_crate(&ws_dup, "crates/b", "foo_bar", true)?;
    ws_dup.write(
        "crates/app/Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nfoo-bar = { path = \"../a\" }\nfoo_bar = { path = \"../b\" }\n",
    )?;
    assert!(matches!(
        generate_registry_code(&ScanConfig::new(
            ws_dup.path("crates/app"),
            ["beamshift-harness-"],
        )),
        Err(RegistryBuildError::DuplicateCrateIdent { ref ident, .. }) if ident == "foo_bar"
    ));
    Ok(())
}

#[test]
fn handles_env_lookup_emit_output_write_errors_and_path_normalization() -> Result<(), TestError> {
    assert_eq!(
        normalize_path(Path::new("/../../a/./b/../c")),
        PathBuf::from("/a/c")
    );
    assert_eq!(
        normalize_path(Path::new("../../a/./b/../c")),
        PathBuf::from("../../a/c")
    );

    let missing_manifest_env = ScanConfig::from_env_lookup(["beamshift-harness-"], |_| None);
    assert!(matches!(
        missing_manifest_env,
        Err(RegistryBuildError::MissingEnvVar {
            name: "CARGO_MANIFEST_DIR"
        })
    ));

    let from_live_env = ScanConfig::from_cargo_env(["beamshift-harness-"])?;
    let mut expected_live = ScanConfig::new(
        env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default(),
        ["beamshift-harness-"],
    );
    if let Some(target) = env::var_os("TARGET").and_then(|value| value.into_string().ok()) {
        expected_live = expected_live.target_triple(target);
    }
    assert_eq!(from_live_env, expected_live);

    let ws = TempWorkspace::new("emit-out")?;
    create_local_crate(&ws, "crates/harness-one", "beamshift-harness-one", true)?;
    ws.write(
        "crates/app/Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nbeamshift-harness-one = { path = \"../harness-one\" }\n",
    )?;

    let app_dir = ws.path("crates/app");
    let config = ScanConfig::from_env_lookup(["beamshift-harness-"], |name| match name {
        "CARGO_MANIFEST_DIR" => Some(app_dir.as_os_str().to_owned()),
        "TARGET" => Some(OsString::from("x86_64-unknown-linux-gnu")),
        _ => None,
    })?;

    let mut buffer = Vec::new();
    let missing_out = emit_to_out_dir_with(&config, |_| None, &mut buffer);
    assert!(matches!(
        missing_out,
        Err(RegistryBuildError::MissingEnvVar { name: "OUT_DIR" })
    ));

    let non_existent_out = ws.path("missing-dir");
    let write_err = write_generated_registry(&config, &non_existent_out);
    assert!(matches!(
        write_err,
        Err(RegistryBuildError::WriteOutput { .. })
    ));
    if let Err(err) = write_err {
        assert!(err.source().is_some());
    }

    let out_dir = ws.path("out");
    fs::create_dir_all(&out_dir)?;
    let out_file = emit_to_out_dir_with(
        &config,
        |name| (name == "OUT_DIR").then(|| out_dir.as_os_str().to_owned()),
        &mut buffer,
    )?;
    assert_eq!(out_file, out_dir.join("registry_generated.rs"));

    let emitted = String::from_utf8_lossy(&buffer);
    let mut expected_paths = [
        ws.path("crates/app/Cargo.toml"),
        ws.path("crates/harness-one/Cargo.toml"),
        ws.path("crates/harness-one/src"),
        ws.path("crates/harness-one/src/register.rs"),
    ];
    expected_paths.sort();
    let mut expected_output = String::new();
    for path in &expected_paths {
        assert!(writeln!(expected_output, "cargo:rerun-if-changed={}", path.display()).is_ok());
    }
    assert_eq!(emitted, expected_output);
    Ok(())
}
