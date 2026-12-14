// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{
    ConfinedOpenError, OpenRegularFileError, copy_dir_confined, open_confined_regular_file,
    open_regular_file,
};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Result<Self, Box<dyn Error>> {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "beamshift-confined-fs-{label}-{}-{nanos}-{seq}",
            process::id()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.path)
            && err.kind() != io::ErrorKind::NotFound
        {
            eprintln!("failed to clean up temp dir {}: {err}", self.path.display());
        }
    }
}

#[test]
fn open_confined_regular_file_opens_nested_file_and_rejects_unsafe_paths()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("confined-open")?;
    let root = dir.path().join("root");
    let outside = dir.path().join("outside");
    fs::create_dir_all(root.join("nested/sub"))?;
    fs::create_dir_all(&outside)?;
    fs::write(root.join("nested/sub/note.txt"), b"confined content")?;
    fs::write(outside.join("secret.txt"), b"outside content")?;

    let mut file = open_confined_regular_file(&root, Path::new("nested/sub/note.txt"))?;
    let mut contents = String::new();
    let bytes_read = file.read_to_string(&mut contents)?;
    assert_eq!(bytes_read, "confined content".len());
    assert_eq!(contents, "confined content");

    assert!(matches!(
        open_confined_regular_file(&root, Path::new("../outside/secret.txt")),
        Err(ConfinedOpenError::InvalidPath)
    ));
    assert!(matches!(
        open_confined_regular_file(&root, Path::new("nested/../../outside/secret.txt")),
        Err(ConfinedOpenError::InvalidPath)
    ));
    assert!(matches!(
        open_confined_regular_file(&root, &outside.join("secret.txt")),
        Err(ConfinedOpenError::InvalidPath)
    ));
    assert!(matches!(
        open_confined_regular_file(&root, Path::new("")),
        Err(ConfinedOpenError::InvalidPath)
    ));
    assert!(matches!(
        open_confined_regular_file(&root, Path::new(".")),
        Err(ConfinedOpenError::InvalidPath)
    ));
    assert!(matches!(
        open_confined_regular_file(&root, Path::new("nested/missing.txt")),
        Err(ConfinedOpenError::NotFound)
    ));
    assert!(matches!(
        open_confined_regular_file(&root, Path::new("nested/sub")),
        Err(ConfinedOpenError::NotRegular)
    ));
    assert!(matches!(
        open_confined_regular_file(&root, Path::new("nested/sub/note.txt/child")),
        Err(ConfinedOpenError::NotRegular)
    ));

    symlink(outside.join("secret.txt"), root.join("leaf-link"))?;
    assert!(matches!(
        open_confined_regular_file(&root, Path::new("leaf-link")),
        Err(ConfinedOpenError::Symlink)
    ));

    symlink(&outside, root.join("dir-link"))?;
    assert!(matches!(
        open_confined_regular_file(&root, Path::new("dir-link/secret.txt")),
        Err(ConfinedOpenError::Symlink)
    ));
    Ok(())
}

#[test]
fn copy_dir_confined_copies_tree_with_private_modes_and_skips_symlinks()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("copy-dir")?;
    let src = dir.path().join("src");
    let dst = dir.path().join("dst");
    let outside = dir.path().join("outside");
    fs::create_dir_all(src.join("deep/sub"))?;
    fs::create_dir_all(&outside)?;
    fs::write(src.join("top.txt"), b"top-data")?;
    fs::write(src.join("deep/sub/inner.bin"), b"inner-data")?;
    fs::write(outside.join("secret.txt"), b"secret")?;
    symlink(outside.join("secret.txt"), src.join("file-link"))?;
    symlink(&outside, src.join("dir-link"))?;

    copy_dir_confined(&src, &dst, &|| false)?;

    assert_eq!(fs::read(dst.join("top.txt"))?, b"top-data");
    assert_eq!(fs::read(dst.join("deep/sub/inner.bin"))?, b"inner-data");
    assert!(!dst.join("file-link").exists());
    assert!(!dst.join("dir-link").exists());

    assert_eq!(fs::metadata(&dst)?.permissions().mode() & 0o777, 0o700);
    assert_eq!(
        fs::metadata(dst.join("deep/sub"))?.permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(dst.join("top.txt"))?.permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(dst.join("deep/sub/inner.bin"))?
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    Ok(())
}

#[test]
fn copy_dir_confined_honours_cancellation() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("copy-cancel")?;
    let src = dir.path().join("src");
    let dst = dir.path().join("dst");
    fs::create_dir_all(&src)?;
    fs::write(src.join("file.txt"), b"payload")?;

    let err = match copy_dir_confined(&src, &dst, &|| true) {
        Ok(()) => return Err(io::Error::other("expected cancelled copy to fail").into()),
        Err(err) => err,
    };
    assert_eq!(err.kind(), io::ErrorKind::Interrupted);
    assert!(!dst.exists());
    Ok(())
}

#[test]
fn open_regular_file_checks_file_kind_and_symlink_policy() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("open-regular")?;
    let file_path = dir.path().join("data.txt");
    let subdir_path = dir.path().join("subdir");
    let link_path = dir.path().join("data-link");
    fs::write(&file_path, b"hello regular")?;
    fs::create_dir(&subdir_path)?;
    symlink(&file_path, &link_path)?;

    let (mut file, meta) = open_regular_file(&file_path, true)?;
    let mut text = String::new();
    let read_bytes = file.read_to_string(&mut text)?;
    assert_eq!(read_bytes, "hello regular".len());
    assert_eq!(meta.len(), "hello regular".len() as u64);
    assert_eq!(text, "hello regular");

    assert!(matches!(
        open_regular_file(&dir.path().join("missing.txt"), true),
        Err(OpenRegularFileError::NotFound)
    ));
    assert!(matches!(
        open_regular_file(&subdir_path, true),
        Err(OpenRegularFileError::NotRegular)
    ));
    assert!(matches!(
        open_regular_file(&link_path, true),
        Err(OpenRegularFileError::NotRegular)
    ));

    let (mut followed, followed_meta) = open_regular_file(&link_path, false)?;
    let mut followed_text = String::new();
    let followed_bytes = followed.read_to_string(&mut followed_text)?;
    assert_eq!(followed_bytes, "hello regular".len());
    assert_eq!(followed_meta.len(), "hello regular".len() as u64);
    assert_eq!(followed_text, "hello regular");
    Ok(())
}
