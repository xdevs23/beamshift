// SPDX-License-Identifier: AGPL-3.0-only

use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use beamshift_harness::HARNESS_MANIFEST_ENV;

mod generated {
    include!(concat!(env!("OUT_DIR"), "/baked_paths_gen.rs"));
}

#[must_use]
pub fn baked_chromium_bin() -> Option<&'static Path> {
    generated::CHROMIUM_BIN.map(Path::new)
}

#[must_use]
pub fn git_bin() -> &'static Path {
    Path::new(generated::GIT_BIN.unwrap_or("git"))
}

#[must_use]
pub fn path_env_with_baked_git() -> Option<OsString> {
    prepend_dir_to_path_env(
        generated::GIT_BIN.and_then(|bin| Path::new(bin).parent()),
        env::var_os("PATH").as_deref(),
    )
}

fn prepend_dir_to_path_env(
    dir: Option<&Path>,
    current_path: Option<&std::ffi::OsStr>,
) -> Option<OsString> {
    let dir = dir?;
    if dir.as_os_str().is_empty() {
        return None;
    }
    let existing: Vec<PathBuf> = current_path
        .map(env::split_paths)
        .into_iter()
        .flatten()
        .collect();
    if existing.iter().any(|entry| entry == dir) {
        return None;
    }
    let mut updated = Vec::with_capacity(existing.len() + 1);
    updated.push(dir.to_path_buf());
    updated.extend(existing);
    env::join_paths(updated).ok()
}

#[must_use]
pub fn resolve_vm_flake(cli: Option<String>) -> Option<String> {
    resolve_string(
        cli,
        env_non_empty("BEAMSHIFT_AGENTIC_VM_FLAKE"),
        generated::VM_FLAKE,
    )
}

#[must_use]
pub fn resolve_vm_flake_attr(cli: Option<String>) -> Option<String> {
    resolve_string(
        cli,
        env_non_empty("BEAMSHIFT_VM_FLAKE_ATTR"),
        generated::VM_FLAKE_ATTR,
    )
}

#[must_use]
pub fn resolve_vm_attach(cli: Option<PathBuf>) -> Option<PathBuf> {
    resolve_path(cli, env_path("BEAMSHIFT_VM_ATTACH"), generated::VM_ATTACH)
}

#[must_use]
pub fn resolve_vm_manager(cli: Option<PathBuf>) -> Option<PathBuf> {
    resolve_path(cli, env_path("BEAMSHIFT_VM_MANAGER"), generated::VM_MANAGER)
}

#[must_use]
pub fn resolve_fonts_dir(cli: Option<PathBuf>) -> Option<PathBuf> {
    resolve_existing_dir(cli, env_path("BEAMSHIFT_FONTS_DIR"), generated::FONTS_DIR)
}

#[must_use]
pub fn resolve_harness_manifest_path() -> Option<PathBuf> {
    resolve_path(
        None,
        env_path(HARNESS_MANIFEST_ENV),
        generated::HARNESS_MANIFEST,
    )
}

fn resolve_string(
    cli: Option<String>,
    env_override: Option<String>,
    baked: Option<&'static str>,
) -> Option<String> {
    cli.or(env_override).or_else(|| baked.map(str::to_owned))
}

fn resolve_path(
    cli: Option<PathBuf>,
    env_override: Option<PathBuf>,
    baked: Option<&'static str>,
) -> Option<PathBuf> {
    cli.or(env_override).or_else(|| baked.map(PathBuf::from))
}

fn resolve_existing_dir(
    cli: Option<PathBuf>,
    env_override: Option<PathBuf>,
    baked: Option<&'static str>,
) -> Option<PathBuf> {
    if let Some(explicit) = cli {
        return Some(explicit);
    }
    if let Some(env_dir) = env_override {
        return env_dir.is_dir().then_some(env_dir);
    }
    baked
        .map(PathBuf::from)
        .filter(|candidate| candidate.is_dir())
}

fn env_non_empty(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.trim().is_empty())
}

fn env_path(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use std::env;
    use std::error::Error;
    use std::ffi::OsStr;
    use std::fs;
    use std::path::{Path, PathBuf};

    use uuid::Uuid;

    use super::{
        git_bin, prepend_dir_to_path_env, resolve_existing_dir, resolve_path, resolve_string,
    };

    #[test]
    fn precedence_prefers_cli_then_env_then_baked() {
        assert_eq!(
            resolve_string(
                Some(String::from("cli")),
                Some(String::from("env")),
                Some("baked")
            )
            .as_deref(),
            Some("cli")
        );
        assert_eq!(
            resolve_string(None, Some(String::from("env")), Some("baked")).as_deref(),
            Some("env")
        );
        assert_eq!(
            resolve_string(None, None, Some("baked")).as_deref(),
            Some("baked")
        );
        assert_eq!(resolve_string(None, None, None), None);

        assert_eq!(
            resolve_path(
                Some(PathBuf::from("/cli")),
                Some(PathBuf::from("/env")),
                Some("/baked")
            ),
            Some(PathBuf::from("/cli"))
        );
        assert_eq!(
            resolve_path(None, Some(PathBuf::from("/env")), Some("/baked")),
            Some(PathBuf::from("/env"))
        );
        assert_eq!(
            resolve_path(None, None, Some("/baked")),
            Some(PathBuf::from("/baked"))
        );
        assert_eq!(resolve_path(None, None, None), None);
    }

    #[test]
    fn resolve_existing_dir_respects_cli_and_filters_missing_defaults() -> Result<(), Box<dyn Error>>
    {
        let dir = env::temp_dir().join(format!("beamshift-baked-fonts-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        let missing = dir.join("missing");

        assert_eq!(
            resolve_existing_dir(Some(missing.clone()), Some(dir.clone()), None),
            Some(missing.clone())
        );
        assert_eq!(
            resolve_existing_dir(None, Some(dir.clone()), None),
            Some(dir.clone())
        );
        assert_eq!(resolve_existing_dir(None, Some(missing), None), None);

        let dir_str = dir.to_string_lossy().into_owned();
        let leaked_baked: &'static str = Box::leak(dir_str.into_boxed_str());
        assert_eq!(
            resolve_existing_dir(None, None, Some(leaked_baked)),
            Some(dir.clone())
        );
        fs::remove_dir_all(&dir)?;
        assert_eq!(resolve_existing_dir(None, None, Some(leaked_baked)), None);
        Ok(())
    }

    #[test]
    fn git_bin_falls_back_to_git_or_uses_baked_path() {
        let resolved = git_bin();
        if let Some(baked) = super::generated::GIT_BIN {
            assert_eq!(resolved, Path::new(baked));
        } else {
            assert_eq!(resolved, Path::new("git"));
        }
    }

    #[test]
    fn prepend_dir_to_path_env_prepends_once_and_preserves_existing_entries() {
        let git_dir = Path::new("/nix/store/abc-git/bin");
        let combined = prepend_dir_to_path_env(Some(git_dir), Some(OsStr::new("/usr/bin:/bin")));
        let expected = env::join_paths([
            PathBuf::from("/nix/store/abc-git/bin"),
            PathBuf::from("/usr/bin"),
            PathBuf::from("/bin"),
        ])
        .ok();
        assert_eq!(combined, expected);
        assert_eq!(
            prepend_dir_to_path_env(
                Some(git_dir),
                Some(OsStr::new("/nix/store/abc-git/bin:/bin"))
            ),
            None
        );
        assert_eq!(
            prepend_dir_to_path_env(Some(git_dir), None),
            env::join_paths([PathBuf::from("/nix/store/abc-git/bin")]).ok()
        );
        assert_eq!(
            prepend_dir_to_path_env(None, Some(OsStr::new("/bin"))),
            None
        );
    }
}
