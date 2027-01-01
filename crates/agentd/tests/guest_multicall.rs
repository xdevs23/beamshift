// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

use std::env;
use std::error::Error;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

const GUEST_BIN: &str = env!("CARGO_BIN_EXE_beamshift-guest");
static SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Result<Self, io::Error> {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!("{label}-{}-{id}", std::process::id()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.path)
            && err.kind() != io::ErrorKind::NotFound
        {
            eprintln!("cleanup failed for {}: {err}", self.path.display());
        }
    }
}

#[test]
fn guest_multicall_dispatches_via_explicit_subcommand_and_symlinks() -> Result<(), Box<dyn Error>> {
    let temp = TempDir::new("beamshift-guest-multicall")?;

    let copy_direct = Command::new(GUEST_BIN)
        .args(["wl-copy", "--version"])
        .output()?;
    assert!(copy_direct.status.success());
    assert!(String::from_utf8_lossy(&copy_direct.stdout).contains("wl-copy"));

    let paste_direct = Command::new(GUEST_BIN)
        .args(["wl-paste", "--version"])
        .output()?;
    assert!(paste_direct.status.success());
    assert!(String::from_utf8_lossy(&paste_direct.stdout).contains("wl-paste"));

    let agentd_direct = Command::new(GUEST_BIN)
        .args(["beamshift-agentd", "--version"])
        .output()?;
    assert!(agentd_direct.status.success());
    assert!(String::from_utf8_lossy(&agentd_direct.stdout).contains("beamshift-agentd"));

    for (name, expected) in [
        ("wl-copy", "wl-copy"),
        ("wl-paste", "wl-paste"),
        ("beamshift-agentd", "beamshift-agentd"),
    ] {
        let link = temp.path.join(name);
        symlink(GUEST_BIN, &link)?;
        let out = Command::new(&link).arg("--version").output()?;
        assert!(out.status.success(), "{name} symlink failed");
        assert!(String::from_utf8_lossy(&out.stdout).contains(expected));
    }

    let unknown = Command::new(GUEST_BIN).arg("does-not-exist").output()?;
    assert!(!unknown.status.success());
    let stderr = String::from_utf8_lossy(&unknown.stderr);
    assert!(stderr.contains("beamshift-guest"));
    assert!(stderr.contains("wl-copy"));

    let invalid_utf8 = OsString::from_vec(vec![0xff, 0xfe]);
    let bad_copy = Command::new(GUEST_BIN)
        .arg("wl-copy")
        .arg(&invalid_utf8)
        .output()?;
    assert_eq!(bad_copy.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad_copy.stderr).contains("UTF-8"));
    Ok(())
}
