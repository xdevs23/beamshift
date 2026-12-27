// SPDX-License-Identifier: AGPL-3.0-only

use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::tests::{TempWorkspace, TestError};
use crate::{ScanConfig, write_generated_registry};

fn run_checked(program: &'static str, command: &mut Command) -> Result<String, TestError> {
    let output = command.output()?;
    if !output.status.success() {
        return Err(TestError::ProcessExit {
            program,
            status: output.status,
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn compile_rlib(
    rustc: &OsString,
    crate_name: &str,
    src: &Path,
    out_rlib: &Path,
    externs: &[(&str, &Path)],
) -> Result<(), TestError> {
    let mut cmd = Command::new(rustc);
    let configured = externs.iter().fold(
        cmd.args([
            "--edition=2024",
            "--crate-name",
            crate_name,
            "--crate-type",
            "rlib",
            "-D",
            "warnings",
            "-o",
        ])
        .arg(out_rlib),
        |builder, (name, path)| {
            builder
                .arg("--extern")
                .arg(format!("{name}={}", path.display()))
        },
    );
    let stdout = run_checked("rustc", configured.arg(src))?;
    assert!(stdout.is_empty());
    Ok(())
}

fn compile_and_run_driver(
    rustc: &OsString,
    src: &Path,
    out_bin: &Path,
    externs: &[(&str, &Path)],
    cfgs: &[&str],
) -> Result<String, TestError> {
    let mut cmd = Command::new(rustc);
    let with_base = cmd
        .args(["--edition=2024", "-D", "warnings", "-o"])
        .arg(out_bin);
    let with_search = if let Some(dir) = out_bin.parent() {
        with_base
            .arg("-L")
            .arg(format!("dependency={}", dir.display()))
    } else {
        with_base
    };
    let with_cfgs = cfgs
        .iter()
        .fold(with_search, |builder, cfg| builder.args(["--cfg", cfg]));
    let configured = externs.iter().fold(with_cfgs, |builder, (name, path)| {
        builder
            .arg("--extern")
            .arg(format!("{name}={}", path.display()))
    });
    let stdout = run_checked("rustc", configured.arg(src))?;
    assert!(stdout.is_empty());
    run_checked("driver", &mut Command::new(out_bin))
}

fn compile_probe_fixture(
    ws: &TempWorkspace,
    rustc: &OsString,
    out_dir: &Path,
    externs: &[(&str, &Path)],
    spec: (&str, &str, &str, &str),
) -> Result<PathBuf, TestError> {
    let (dir, pkg, crate_name, label) = spec;
    ws.write(
        &format!("{dir}/Cargo.toml"),
        &format!("[package]\nname = \"{pkg}\"\nversion = \"0.1.0\"\n"),
    )?;
    ws.write(&format!("{dir}/src/lib.rs"), "pub mod register;\n")?;
    ws.write(
        &format!("{dir}/src/register.rs"),
        &format!(
            "use std::sync::Arc;\nuse test_contract::Probe;\nstruct Entry;\nimpl Probe for Entry {{ fn label(&self) -> &'static str {{ \"{label}\" }} }}\npub fn register(registry: &mut ::beamshift_registry::Registry) {{ let entry: Arc<dyn Probe> = Arc::new(Entry); registry.push(entry); }}\n"
        ),
    )?;
    let rlib = out_dir.join(format!("lib{crate_name}.rlib"));
    compile_rlib(
        rustc,
        crate_name,
        &ws.path(&format!("{dir}/src/lib.rs")),
        &rlib,
        externs,
    )?;
    Ok(rlib)
}

#[test]
fn generated_registry_compiles_and_registers_trait_objects_with_rustc() -> Result<(), TestError> {
    let ws = TempWorkspace::new("compile-check")?;
    let out_dir = ws.path("build");
    fs::create_dir_all(&out_dir)?;

    let rustc = env::var_os("RUSTC").unwrap_or_else(|| OsString::from("rustc"));
    let registry_src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../registry/src/lib.rs");
    let registry_rlib = out_dir.join("libbeamshift_registry.rlib");
    compile_rlib(
        &rustc,
        "beamshift_registry",
        &registry_src,
        &registry_rlib,
        &[],
    )?;

    ws.write(
        "crates/contract/src/lib.rs",
        "pub trait Probe: Send + Sync {\n    fn label(&self) -> &'static str;\n}\n",
    )?;
    let contract_rlib = out_dir.join("libtest_contract.rlib");
    compile_rlib(
        &rustc,
        "test_contract",
        &ws.path("crates/contract/src/lib.rs"),
        &contract_rlib,
        &[],
    )?;

    let shared_externs = [
        ("beamshift_registry", registry_rlib.as_path()),
        ("test_contract", contract_rlib.as_path()),
    ];
    let alpha_rlib = compile_probe_fixture(
        &ws,
        &rustc,
        &out_dir,
        &shared_externs,
        (
            "crates/harness-alpha",
            "beamshift-harness-alpha",
            "beamshift_harness_alpha",
            "alpha",
        ),
    )?;
    let beta_rlib = compile_probe_fixture(
        &ws,
        &rustc,
        &out_dir,
        &shared_externs,
        (
            "crates/harness-beta",
            "beamshift-harness-beta",
            "beamshift_harness_beta",
            "beta",
        ),
    )?;

    ws.write(
        "crates/app/Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[features]\nextra = [\"dep:beamshift-harness-beta\"]\n\n[dependencies]\nbeamshift-harness-alpha = { path = \"../harness-alpha\" }\nbeamshift-harness-beta = { path = \"../harness-beta\", optional = true }\n",
    )?;
    let (generated_path, generated) = write_generated_registry(
        &ScanConfig::new(ws.path("crates/app"), ["beamshift-harness-"]),
        &out_dir,
    )?;
    assert_eq!(generated.registrations.len(), 2);

    let driver_src = ws.path("driver.rs");
    ws.write(
        "driver.rs",
        &format!(
            "include!({generated_path:?});\nfn main() {{\n    let registry = register_all();\n    let labels: Vec<&str> = registry.all::<dyn ::test_contract::Probe>().iter().map(|p| p.label()).collect();\n    println!(\"{{}}\", labels.join(\",\"));\n}}\n"
        ),
    )?;

    let out_off = compile_and_run_driver(
        &rustc,
        &driver_src,
        &out_dir.join("driver_off"),
        &[
            ("beamshift_registry", &registry_rlib),
            ("test_contract", &contract_rlib),
            ("beamshift_harness_alpha", &alpha_rlib),
        ],
        &[],
    )?;
    assert_eq!(out_off.trim(), "alpha");

    let out_on = compile_and_run_driver(
        &rustc,
        &driver_src,
        &out_dir.join("driver_on"),
        &[
            ("beamshift_registry", &registry_rlib),
            ("test_contract", &contract_rlib),
            ("beamshift_harness_alpha", &alpha_rlib),
            ("beamshift_harness_beta", &beta_rlib),
        ],
        &["feature=\"extra\""],
    )?;
    assert_eq!(out_on.trim(), "alpha,beta");
    Ok(())
}

#[test]
fn empty_generated_registry_compiles_warning_free_with_rustc() -> Result<(), TestError> {
    let ws = TempWorkspace::new("compile-empty")?;
    let out_dir = ws.path("build");
    fs::create_dir_all(&out_dir)?;

    let rustc = env::var_os("RUSTC").unwrap_or_else(|| OsString::from("rustc"));
    let registry_src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../registry/src/lib.rs");
    let registry_rlib = out_dir.join("libbeamshift_registry.rlib");
    compile_rlib(
        &rustc,
        "beamshift_registry",
        &registry_src,
        &registry_rlib,
        &[],
    )?;

    ws.write(
        "crates/empty/Cargo.toml",
        "[package]\nname = \"empty\"\nversion = \"0.1.0\"\n",
    )?;
    let (empty_generated, empty_meta) = write_generated_registry(
        &ScanConfig::new(ws.path("crates/empty"), ["beamshift-harness-"])
            .output_file_name("empty_registry.rs"),
        &out_dir,
    )?;
    assert!(empty_meta.registrations.is_empty());

    let empty_driver_src = ws.path("empty_driver.rs");
    ws.write(
        "empty_driver.rs",
        &format!(
            "include!({empty_generated:?});\nfn main() {{\n    assert!(register_all().is_empty());\n}}\n"
        ),
    )?;
    let out_empty = compile_and_run_driver(
        &rustc,
        &empty_driver_src,
        &out_dir.join("driver_empty"),
        &[("beamshift_registry", &registry_rlib)],
        &[],
    )?;
    assert!(out_empty.is_empty());
    Ok(())
}
