// SPDX-License-Identifier: AGPL-3.0-only

use std::env;
use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::{RegistryBuildError, ScanConfig, generate_registry_code, write_generated_registry};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
pub(super) enum TestError {
    Io(io::Error),
    Build(RegistryBuildError),
    ProcessExit {
        program: &'static str,
        status: process::ExitStatus,
        stderr: String,
    },
}

impl fmt::Display for TestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "io error: {err}"),
            Self::Build(err) => write!(f, "registry build error: {err}"),
            Self::ProcessExit {
                program,
                status,
                stderr,
            } => write!(f, "{program} exited with {status}: {stderr}"),
        }
    }
}

impl Error for TestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Build(err) => Some(err),
            Self::ProcessExit { .. } => None,
        }
    }
}

impl From<io::Error> for TestError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<RegistryBuildError> for TestError {
    fn from(value: RegistryBuildError) -> Self {
        Self::Build(value)
    }
}

pub(super) struct TempWorkspace {
    root: PathBuf,
}

impl TempWorkspace {
    pub(super) fn new(label: &str) -> Result<Self, io::Error> {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = env::temp_dir().join(format!(
            "beamshift-registry-build-{label}-{}-{id}",
            process::id()
        ));
        fs::create_dir_all(&root)?;
        Ok(Self { root })
    }

    pub(super) fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    pub(super) fn write(&self, relative: &str, content: &str) -> Result<(), io::Error> {
        let full = self.path(relative);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&full, content)
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.root) {
            eprintln!(
                "failed to clean up temp workspace {}: {err}",
                self.root.display()
            );
        }
    }
}

pub(super) fn create_local_crate(
    ws: &TempWorkspace,
    relative_dir: &str,
    package_name: &str,
    with_register_rs: bool,
) -> Result<(), io::Error> {
    let manifest = format!("[package]\nname = \"{package_name}\"\nversion = \"0.1.0\"\n");
    ws.write(&format!("{relative_dir}/Cargo.toml"), &manifest)?;
    if with_register_rs {
        ws.write(&format!("{relative_dir}/src/lib.rs"), "pub mod register;\n")?;
        ws.write(
            &format!("{relative_dir}/src/register.rs"),
            "pub fn register(registry: &mut ::beamshift_registry::Registry) {\n    registry.push(::std::sync::Arc::new(String::from(\"fixture\")));\n}\n",
        )?;
    } else {
        ws.write(&format!("{relative_dir}/src/lib.rs"), "")?;
    }
    Ok(())
}

#[test]
fn discovers_direct_path_dependencies_in_deterministic_order() -> Result<(), TestError> {
    let ws = TempWorkspace::new("direct-path")?;
    create_local_crate(&ws, "crates/harness-zeta", "beamshift-harness-zeta", true)?;
    create_local_crate(&ws, "crates/harness-alpha", "beamshift-harness-alpha", true)?;
    create_local_crate(&ws, "crates/core", "beamshift-core", false)?;

    let app_dir = ws.path("crates/app");
    ws.write(
        "crates/app/Cargo.toml",
        r#"[package]
name = "beamshift-app"
version = "0.1.0"

[dependencies]
serde = "1.0"
beamshift-core = { path = "../core" }
beamshift-harness-zeta = { path = "../harness-zeta" }
beamshift-harness-alpha = { path = "../harness-alpha" }
"#,
    )?;

    let config = ScanConfig::new(&app_dir, ["beamshift-harness-"]);
    let generated = generate_registry_code(&config)?;

    let idents: Vec<&str> = generated
        .registrations
        .iter()
        .map(|entry| entry.crate_ident.as_str())
        .collect();
    assert_eq!(
        idents,
        vec!["beamshift_harness_alpha", "beamshift_harness_zeta"]
    );

    let expected_source = "\
pub fn register_all() -> ::beamshift_registry::Registry {
    let mut registry = ::beamshift_registry::Registry::new();
    ::beamshift_harness_alpha::register::register(&mut registry);
    ::beamshift_harness_zeta::register::register(&mut registry);
    registry
}
";
    assert_eq!(generated.source_code, expected_source);
    assert!(
        generated
            .rerun_if_changed
            .contains(&ws.path("crates/app/Cargo.toml"))
    );
    assert!(
        generated
            .rerun_if_changed
            .contains(&ws.path("crates/core/Cargo.toml"))
    );
    assert!(
        generated
            .rerun_if_changed
            .contains(&ws.path("crates/core/src"))
    );
    assert!(
        generated
            .rerun_if_changed
            .contains(&ws.path("crates/harness-alpha/src/register.rs"))
    );
    assert!(
        generated
            .rerun_if_changed
            .contains(&ws.path("crates/harness-zeta/src/register.rs"))
    );
    Ok(())
}

#[test]
fn resolves_workspace_path_dependencies_and_ignores_workspace_registry_deps()
-> Result<(), TestError> {
    let ws = TempWorkspace::new("workspace-deps")?;
    ws.write(
        "Cargo.toml",
        r#"[workspace]
members = ["crates/app", "crates/harness-cc", "crates/helper"]

[workspace.dependencies]
beamshift-harness-cc = { path = "crates/harness-cc" }
beamshift-helper = { path = "crates/helper" }
serde = "=1.0.229"
tokio = { version = "=1.54.1", features = ["rt"] }
"#,
    )?;
    create_local_crate(&ws, "crates/harness-cc", "beamshift-harness-cc", true)?;
    create_local_crate(&ws, "crates/helper", "beamshift-helper", false)?;
    ws.write(
        "crates/app/Cargo.toml",
        r#"[package]
name = "beamshift-app"
version = "0.1.0"

[dependencies]
beamshift-harness-cc = { workspace = true }
beamshift-helper = { workspace = true }
serde = { workspace = true }
tokio = { workspace = true }
"#,
    )?;

    let generated = generate_registry_code(&ScanConfig::new(
        ws.path("crates/app"),
        ["beamshift-harness-"],
    ))?;

    assert_eq!(generated.registrations.len(), 1);
    assert_eq!(
        generated.registrations[0].dependency_name,
        "beamshift-harness-cc"
    );
    assert_eq!(
        generated.registrations[0].package_name,
        "beamshift-harness-cc"
    );
    assert_eq!(
        generated.registrations[0].crate_ident,
        "beamshift_harness_cc"
    );
    assert!(
        generated
            .source_code
            .contains("::beamshift_harness_cc::register::register(&mut registry);")
    );
    assert!(generated.rerun_if_changed.contains(&ws.path("Cargo.toml")));
    assert!(
        generated
            .rerun_if_changed
            .contains(&ws.path("crates/harness-cc/src/register.rs"))
    );
    Ok(())
}

#[test]
fn handles_renamed_dependencies_using_alias_as_crate_ident_and_package_for_prefix_check()
-> Result<(), TestError> {
    let ws = TempWorkspace::new("renamed-dep")?;
    create_local_crate(&ws, "crates/harness-foo", "beamshift-harness-foo", true)?;
    create_local_crate(
        &ws,
        "crates/harness-broken",
        "beamshift-harness-broken",
        false,
    )?;

    ws.write(
        "crates/app-ok/Cargo.toml",
        r#"[package]
name = "beamshift-app-ok"
version = "0.1.0"

[dependencies]
my-alias = { package = "beamshift-harness-foo", path = "../harness-foo" }
"#,
    )?;
    let generated = generate_registry_code(&ScanConfig::new(
        ws.path("crates/app-ok"),
        ["beamshift-harness-"],
    ))?;
    assert_eq!(generated.registrations.len(), 1);
    assert_eq!(generated.registrations[0].dependency_name, "my-alias");
    assert_eq!(
        generated.registrations[0].package_name,
        "beamshift-harness-foo"
    );
    assert_eq!(generated.registrations[0].crate_ident, "my_alias");
    assert!(
        generated
            .source_code
            .contains("::my_alias::register::register(&mut registry);")
    );

    ws.write(
        "crates/app-bad/Cargo.toml",
        r#"[package]
name = "beamshift-app-bad"
version = "0.1.0"

[dependencies]
broken-alias = { package = "beamshift-harness-broken", path = "../harness-broken" }
"#,
    )?;
    let err = generate_registry_code(&ScanConfig::new(
        ws.path("crates/app-bad"),
        ["beamshift-harness-"],
    ));
    assert!(matches!(
        err,
        Err(RegistryBuildError::MissingRegisterModule {
            ref dependency,
            ref package_name,
            ref expected_path,
        }) if dependency == "broken-alias"
            && package_name == "beamshift-harness-broken"
            && expected_path == &ws.path("crates/harness-broken/src/register.rs")
    ));
    if let Err(err) = err {
        assert!(err.source().is_none());
        assert!(err.to_string().contains("beamshift-harness-broken"));
        assert!(err.to_string().contains("register.rs"));
    }
    Ok(())
}

#[test]
fn removing_dependency_line_regenerates_without_that_crate_and_handles_empty_set()
-> Result<(), TestError> {
    let ws = TempWorkspace::new("remove-dep")?;
    create_local_crate(&ws, "crates/harness-alpha", "beamshift-harness-alpha", true)?;
    create_local_crate(&ws, "crates/harness-beta", "beamshift-harness-beta", true)?;

    let app_dir = ws.path("crates/app");
    let out_dir = ws.path("out");
    fs::create_dir_all(&out_dir)?;

    ws.write(
        "crates/app/Cargo.toml",
        r#"[package]
name = "beamshift-app"
version = "0.1.0"

[dependencies]
beamshift-harness-alpha = { path = "../harness-alpha" }
beamshift-harness-beta = { path = "../harness-beta" }
"#,
    )?;
    let config =
        ScanConfig::new(&app_dir, ["beamshift-harness-"]).output_file_name("custom_registry.rs");

    let (output_path, first) = write_generated_registry(&config, &out_dir)?;
    assert_eq!(output_path, out_dir.join("custom_registry.rs"));
    assert_eq!(first.registrations.len(), 2);
    assert_eq!(fs::read_to_string(&output_path)?, first.source_code);

    ws.write(
        "crates/app/Cargo.toml",
        r#"[package]
name = "beamshift-app"
version = "0.1.0"

[dependencies]
beamshift-harness-beta = { path = "../harness-beta" }
"#,
    )?;
    let (second_path, second) = write_generated_registry(&config, &out_dir)?;
    assert_eq!(second_path, output_path);
    assert_eq!(second.registrations.len(), 1);
    assert!(!second.source_code.contains("beamshift_harness_alpha"));
    assert!(
        second
            .source_code
            .contains("::beamshift_harness_beta::register::register(&mut registry);")
    );

    ws.write(
        "crates/app/Cargo.toml",
        r#"[package]
name = "beamshift-app"
version = "0.1.0"

[dependencies]
"#,
    )?;
    let (empty_path, empty) = write_generated_registry(&config, &out_dir)?;
    assert_eq!(empty_path, output_path);
    assert_eq!(empty.registrations, Vec::new());
    assert_eq!(
        empty.source_code,
        "\
pub fn register_all() -> ::beamshift_registry::Registry {
    ::beamshift_registry::Registry::new()
}
"
    );
    Ok(())
}

#[test]
fn emits_exact_rerun_if_changed_paths_for_crate_workspace_and_local_deps() -> Result<(), TestError>
{
    let ws = TempWorkspace::new("rerun-paths")?;
    ws.write(
        "Cargo.toml",
        r#"[workspace]
members = ["crates/app", "crates/harness-one", "crates/plain"]

[workspace.dependencies]
beamshift-harness-one = { path = "crates/harness-one" }
"#,
    )?;
    create_local_crate(&ws, "crates/harness-one", "beamshift-harness-one", true)?;
    create_local_crate(&ws, "crates/plain", "beamshift-plain", false)?;
    ws.write(
        "crates/app/Cargo.toml",
        r#"[package]
name = "app"
version = "0.1.0"

[dependencies]
beamshift-harness-one = { workspace = true }
beamshift-plain = { path = "../plain" }
serde = "1.0"
"#,
    )?;

    let generated = generate_registry_code(&ScanConfig::new(
        ws.path("crates/app"),
        ["beamshift-harness-"],
    ))?;
    let mut expected = vec![
        ws.path("Cargo.toml"),
        ws.path("crates/app/Cargo.toml"),
        ws.path("crates/harness-one/Cargo.toml"),
        ws.path("crates/harness-one/src"),
        ws.path("crates/harness-one/src/register.rs"),
        ws.path("crates/plain/Cargo.toml"),
        ws.path("crates/plain/src"),
    ];
    expected.sort();
    assert_eq!(generated.rerun_if_changed, expected);
    Ok(())
}
