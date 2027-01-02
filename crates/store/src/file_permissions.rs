// SPDX-License-Identifier: AGPL-3.0-only

use std::path::{Path, PathBuf};

use crate::StoreError;

#[cfg(unix)]
use std::fs::{self, OpenOptions, Permissions};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

#[cfg(unix)]
const OWNER_DIR_MODE: u32 = 0o700;
#[cfg(unix)]
const OWNER_FILE_MODE: u32 = 0o600;

#[cfg(unix)]
fn sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> Result<(), StoreError> {
    fs::set_permissions(path, Permissions::from_mode(mode)).map_err(|source| {
        StoreError::CreateDirectory {
            path: path.to_path_buf(),
            source,
        }
    })
}

#[cfg(unix)]
pub(crate) fn enforce_owner_only_dir(data_dir: &Path) -> Result<(), StoreError> {
    set_mode(data_dir, OWNER_DIR_MODE)
}

#[cfg(not(unix))]
pub(crate) fn enforce_owner_only_dir(_data_dir: &Path) -> Result<(), StoreError> {
    Ok(())
}

#[cfg(unix)]
pub(crate) fn prepare_owner_only_db_file(db_path: &Path) -> Result<(), StoreError> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(OWNER_FILE_MODE)
        .open(db_path)
        .map_err(|source| StoreError::CreateDirectory {
            path: db_path.to_path_buf(),
            source,
        })?;
    drop(file);
    tighten_db_sidecar_permissions(db_path)
}

#[cfg(not(unix))]
pub(crate) fn prepare_owner_only_db_file(_db_path: &Path) -> Result<(), StoreError> {
    Ok(())
}

#[cfg(unix)]
pub(crate) fn tighten_db_sidecar_permissions(db_path: &Path) -> Result<(), StoreError> {
    for candidate in [
        db_path.to_path_buf(),
        sidecar_path(db_path, "-wal"),
        sidecar_path(db_path, "-shm"),
    ] {
        if candidate.exists() {
            set_mode(&candidate, OWNER_FILE_MODE)?;
        }
    }
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn tighten_db_sidecar_permissions(_db_path: &Path) -> Result<(), StoreError> {
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use std::error::Error;
    use std::fmt::Write as _;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use crate::SqliteStore;

    #[test]
    fn sqlite_store_sets_owner_only_permissions_on_dir_and_db_files() -> Result<(), Box<dyn Error>>
    {
        let mut bytes = [0_u8; 8];
        getrandom::fill(&mut bytes)
            .map_err(|err| std::io::Error::other(format!("getrandom failed: {err}")))?;
        let mut suffix = String::with_capacity(16);
        for byte in bytes {
            write!(&mut suffix, "{byte:02x}")?;
        }
        let dir = std::env::temp_dir().join(format!("beamshift-perms-{suffix}"));
        let store = SqliteStore::open(&dir)?;

        let dir_mode = fs::metadata(&dir)?.permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);

        let db_path = store.path().to_path_buf();
        let db_mode = fs::metadata(&db_path)?.permissions().mode() & 0o777;
        assert_eq!(db_mode, 0o600);

        for ext in ["-wal", "-shm"] {
            let sidecar = super::sidecar_path(&db_path, ext);
            if sidecar.exists() {
                let mode = fs::metadata(&sidecar)?.permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "unexpected mode for {}", sidecar.display());
            }
        }

        drop(store);
        fs::remove_dir_all(&dir)?;
        Ok(())
    }
}
