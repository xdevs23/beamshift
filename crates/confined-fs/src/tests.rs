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
    ConfinedOpenError, ConfinedPathError, ConfinedRoot, OpenRegularFileError, copy_dir_confined,
    open_confined_regular_file, open_regular_file, paths_equivalent,
    paths_equivalent_with_resolved, resolve_existing_dir, resolve_existing_path,
    resolve_existing_regular_file, resolve_or_keep, resolve_with_existing_parent,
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

#[test]
fn confined_root_open_and_open_nofollow_validate_directory_roots() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("confined-root-open")?;
    let real_dir = dir.path().join("real");
    let file_path = dir.path().join("plain.txt");
    let link_dir = dir.path().join("link-dir");
    fs::create_dir(&real_dir)?;
    fs::write(&file_path, b"not a directory")?;
    symlink(&real_dir, &link_dir)?;

    let expected = resolve_existing_path(&real_dir)?;
    let opened = ConfinedRoot::open(&real_dir)?;
    assert_eq!(opened.as_path(), expected.as_path());
    assert_eq!(opened.clone().into_path_buf(), expected);

    let via_symlink = ConfinedRoot::open(&link_dir)?;
    assert_eq!(via_symlink.as_path(), expected.as_path());

    let nofollow_real = ConfinedRoot::open_nofollow(&real_dir)?;
    assert_eq!(nofollow_real.as_path(), expected.as_path());

    assert!(matches!(
        ConfinedRoot::open(&dir.path().join("missing")),
        Err(ConfinedPathError::NotFound)
    ));
    assert!(matches!(
        ConfinedRoot::open(&file_path),
        Err(ConfinedPathError::NotDirectory)
    ));
    assert!(matches!(
        ConfinedRoot::open_nofollow(&link_dir),
        Err(ConfinedPathError::Symlink)
    ));
    let trailing_slash_link = PathBuf::from(format!("{}/", link_dir.display()));
    assert!(matches!(
        ConfinedRoot::open_nofollow(&trailing_slash_link),
        Err(ConfinedPathError::Symlink)
    ));
    assert!(matches!(
        ConfinedRoot::open_nofollow(&file_path),
        Err(ConfinedPathError::NotDirectory)
    ));
    Ok(())
}

#[test]
fn confined_root_resolves_directories_within_and_blocks_escapes() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("confined-root-dirs")?;
    let root_dir = dir.path().join("root");
    let outside_dir = dir.path().join("outside");
    fs::create_dir_all(root_dir.join("nested/sub"))?;
    fs::create_dir_all(&outside_dir)?;

    let nested_file = root_dir.join("nested/sub/note.txt");
    let outside_file = outside_dir.join("secret.txt");
    fs::write(&nested_file, b"inside")?;
    fs::write(&outside_file, b"outside")?;

    symlink(&outside_dir, root_dir.join("escape-dir"))?;
    symlink(root_dir.join("nested"), root_dir.join("internal-dir"))?;

    let root = ConfinedRoot::open(&root_dir)?;
    let expected_nested = resolve_existing_path(&nested_file)?;
    let expected_sub = resolve_existing_path(&root_dir.join("nested/sub"))?;

    assert_eq!(
        root.resolve_existing_within(Path::new("nested/sub/note.txt"))?,
        expected_nested
    );
    assert_eq!(root.resolve_existing_within(&nested_file)?, expected_nested);
    assert!(root.contains_path(Path::new("nested/sub/note.txt"))?);
    assert!(!root.contains_path(&outside_file)?);
    assert!(!root.contains_path(Path::new("../outside/secret.txt"))?);

    assert_eq!(
        root.resolve_dir_within(Path::new("nested/sub"))?,
        expected_sub
    );
    assert_eq!(
        root.resolve_dir_nofollow(Path::new("nested/sub"))?,
        expected_sub
    );
    assert!(matches!(
        root.resolve_dir_within(Path::new("nested/sub/note.txt")),
        Err(ConfinedPathError::NotDirectory)
    ));
    assert!(matches!(
        root.resolve_dir_nofollow(Path::new("internal-dir")),
        Err(ConfinedPathError::Symlink)
    ));
    assert!(matches!(
        root.resolve_dir_nofollow(Path::new("internal-dir/")),
        Err(ConfinedPathError::Symlink)
    ));
    assert!(matches!(
        root.resolve_dir_within(Path::new("escape-dir")),
        Err(ConfinedPathError::OutsideRoot)
    ));
    Ok(())
}

#[test]
fn confined_root_resolves_regular_files_and_enforces_symlink_policies() -> Result<(), Box<dyn Error>>
{
    let dir = TempDir::new("confined-root-files")?;
    let root_dir = dir.path().join("root");
    let outside_dir = dir.path().join("outside");
    fs::create_dir_all(root_dir.join("nested/sub"))?;
    fs::create_dir_all(&outside_dir)?;

    let nested_file = root_dir.join("nested/sub/note.txt");
    let outside_file = outside_dir.join("secret.txt");
    fs::write(&nested_file, b"inside")?;
    fs::write(&outside_file, b"outside")?;

    symlink(&nested_file, root_dir.join("internal-link.txt"))?;
    symlink(&outside_file, root_dir.join("escape-link.txt"))?;
    symlink(&outside_dir, root_dir.join("escape-dir"))?;
    symlink(root_dir.join("nested"), root_dir.join("internal-dir"))?;

    let root = ConfinedRoot::open(&root_dir)?;
    let expected_nested = resolve_existing_path(&nested_file)?;

    assert_eq!(
        root.resolve_regular_file(Path::new("nested/sub/note.txt"))?,
        expected_nested
    );
    assert_eq!(
        root.resolve_regular_file(Path::new("internal-link.txt"))?,
        expected_nested
    );
    assert_eq!(
        root.resolve_regular_file(Path::new("internal-dir/sub/note.txt"))?,
        expected_nested
    );
    assert!(matches!(
        root.resolve_regular_file(Path::new("escape-link.txt")),
        Err(ConfinedPathError::OutsideRoot)
    ));
    assert!(matches!(
        root.resolve_regular_file(Path::new("escape-dir/secret.txt")),
        Err(ConfinedPathError::OutsideRoot)
    ));
    assert!(matches!(
        root.resolve_regular_file(Path::new("../outside/secret.txt")),
        Err(ConfinedPathError::OutsideRoot)
    ));
    assert!(matches!(
        root.resolve_regular_file(Path::new("nested/sub")),
        Err(ConfinedPathError::NotRegular)
    ));

    assert_eq!(
        root.resolve_regular_file_nofollow(Path::new("nested/sub/note.txt"))?,
        expected_nested
    );
    assert!(matches!(
        root.resolve_regular_file_nofollow(Path::new("internal-link.txt")),
        Err(ConfinedPathError::Symlink)
    ));
    assert!(matches!(
        root.resolve_regular_file_nofollow(Path::new("escape-link.txt")),
        Err(ConfinedPathError::Symlink)
    ));
    assert!(matches!(
        root.resolve_regular_file_nofollow(Path::new("escape-dir/secret.txt")),
        Err(ConfinedPathError::OutsideRoot)
    ));
    assert!(matches!(
        root.resolve_regular_file_nofollow(Path::new("nested/sub")),
        Err(ConfinedPathError::NotRegular)
    ));

    let mut opened = root.open_regular_file_within(Path::new("nested/sub/note.txt"))?;
    let mut text = String::new();
    let bytes = opened.read_to_string(&mut text)?;
    assert_eq!(bytes, "inside".len());
    assert_eq!(text, "inside");
    assert!(matches!(
        root.open_regular_file_within(Path::new("internal-link.txt")),
        Err(ConfinedOpenError::Symlink)
    ));
    Ok(())
}

#[test]
fn path_equivalence_overlap_and_resolution_helpers_handle_symlinks_and_missing_paths()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("path-helpers")?;
    let base = dir.path().join("base");
    let child = base.join("child");
    let sibling = dir.path().join("sibling");
    let file_path = base.join("item.txt");
    let alias_base = dir.path().join("base-alias");
    fs::create_dir_all(&child)?;
    fs::create_dir_all(&sibling)?;
    fs::write(&file_path, b"item")?;
    symlink(&base, &alias_base)?;

    assert!(paths_equivalent(&base, &base));
    assert!(paths_equivalent(&base, &alias_base));
    assert!(!paths_equivalent(&base, &sibling));
    assert!(!paths_equivalent(Path::new(""), &base));
    assert!(!paths_equivalent(&base, &dir.path().join("nonexistent")));
    assert!(paths_equivalent(
        &dir.path().join("missing-a"),
        &dir.path().join("missing-a")
    ));

    let resolved_base = resolve_existing_path(&base)?;
    assert!(paths_equivalent_with_resolved(
        &base,
        Some(&resolved_base),
        &alias_base
    ));
    assert!(!paths_equivalent_with_resolved(&base, None, &alias_base));

    let base_root = ConfinedRoot::open(&base)?;
    assert!(base_root.contains_or_overlaps(&base));
    assert!(base_root.contains_or_overlaps(&alias_base));
    assert!(base_root.contains_or_overlaps(&child));
    assert!(base_root.contains_or_overlaps(dir.path()));
    assert!(base_root.contains_or_overlaps(&base.join("future-child")));
    assert!(base_root.contains_or_overlaps(&alias_base.join("future-child")));
    assert!(!base_root.contains_or_overlaps(&sibling));
    assert!(!base_root.contains_or_overlaps(&sibling.join("future-child")));

    assert_eq!(
        resolve_with_existing_parent(&alias_base.join("future-child")),
        Some(resolved_base.join("future-child"))
    );
    assert_eq!(
        resolve_with_existing_parent(&dir.path().join("no-parent/child")),
        None
    );

    assert_eq!(resolve_existing_dir(&alias_base)?, resolved_base);
    assert!(matches!(
        resolve_existing_dir(&file_path),
        Err(ConfinedPathError::NotDirectory)
    ));
    assert_eq!(
        resolve_existing_regular_file(&alias_base.join("item.txt"))?,
        resolved_base.join("item.txt")
    );
    assert!(matches!(
        resolve_existing_regular_file(&base),
        Err(ConfinedPathError::NotRegular)
    ));

    let missing = dir.path().join("still-missing");
    assert_eq!(resolve_or_keep(alias_base), resolved_base);
    assert_eq!(resolve_or_keep(missing.clone()), missing);
    Ok(())
}
