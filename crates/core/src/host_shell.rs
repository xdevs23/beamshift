// SPDX-License-Identifier: AGPL-3.0-only

use std::env;
use std::path::{Path, PathBuf};

#[must_use]
pub fn host_shell_name() -> String {
    resolve_host_shell().1
}

#[must_use]
pub fn resolve_host_shell() -> (PathBuf, String) {
    let env_shell = env::var_os("SHELL")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_file());

    let shell_path = env_shell.unwrap_or_else(|| {
        [
            "/run/current-system/sw/bin/bash",
            "/bin/bash",
            "/usr/bin/bash",
            "/bin/sh",
        ]
        .into_iter()
        .map(PathBuf::from)
        .find(|candidate| candidate.is_file())
        .unwrap_or_else(|| PathBuf::from("sh"))
    });

    let shell_name = Path::new(&shell_path).file_name().map_or_else(
        || String::from("sh"),
        |name| name.to_string_lossy().into_owned(),
    );

    (shell_path, shell_name)
}
