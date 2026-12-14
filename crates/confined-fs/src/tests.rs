// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{
    ConfinedDir, ConfinedFileMoveError, ConfinedOpenError, ConfinedPathError, ConfinedRoot,
    OpenRegularFileError, copy_dir_confined, find_deepest_containing_root,
    open_confined_regular_file, open_regular_file, paths_equivalent_with_resolved,
    resolve_existing_path, resolve_existing_regular_file, resolve_or_keep,
    resolve_with_existing_parent,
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

    let (mut file, meta) = open_confined_regular_file(&root, Path::new("nested/sub/note.txt"))?;
    let mut contents = String::new();
    let bytes_read = file.read_to_string(&mut contents)?;
    assert_eq!(bytes_read, "confined content".len());
    assert_eq!(meta.len(), "confined content".len() as u64);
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
        open_confined_regular_file(&root, Path::new("nested/sub/note.txt/")),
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

    symlink(root.join("nested"), root.join("internal-dir"))?;
    assert!(matches!(
        open_confined_regular_file(&root, Path::new("internal-dir/sub/note.txt")),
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
    let link_file = dir.path().join("link-file");
    fs::create_dir(&real_dir)?;
    fs::write(&file_path, b"not a directory")?;
    symlink(&real_dir, &link_dir)?;
    symlink(&file_path, &link_file)?;

    let expected = resolve_existing_path(&real_dir)?;
    let expected_file = resolve_existing_path(&file_path)?;
    let opened = ConfinedRoot::open(&real_dir)?;
    assert_eq!(opened.as_path(), expected.as_path());
    assert_eq!(opened.clone().into_path_buf(), expected);

    let via_symlink = ConfinedRoot::open(&link_dir)?;
    assert_eq!(via_symlink.as_path(), expected.as_path());

    let nofollow_real = ConfinedRoot::open_nofollow(&real_dir)?;
    assert_eq!(nofollow_real.as_path(), expected.as_path());

    let trailing_slash_real = PathBuf::from(format!("{}/", real_dir.display()));
    assert_eq!(
        ConfinedRoot::open_nofollow(&trailing_slash_real)?.as_path(),
        expected.as_path()
    );

    assert!(matches!(
        ConfinedRoot::open(&dir.path().join("missing")),
        Err(ConfinedPathError::NotFound)
    ));
    match ConfinedRoot::open(&link_file) {
        Err(ConfinedPathError::NotDirectory(resolved)) => assert_eq!(resolved, expected_file),
        other => {
            return Err(io::Error::other(format!("expected NotDirectory, got {other:?}")).into());
        }
    }
    assert!(matches!(
        ConfinedRoot::open(&file_path.join("child")),
        Err(ConfinedPathError::Io(ref err)) if err.kind() == io::ErrorKind::NotADirectory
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
        Err(ConfinedPathError::NotDirectory(ref resolved)) if resolved == &expected_file
    ));
    let trailing_slash_file = PathBuf::from(format!("{}/", file_path.display()));
    assert!(matches!(
        ConfinedRoot::open_nofollow(&trailing_slash_file),
        Err(ConfinedPathError::NotDirectory(ref resolved)) if resolved == &expected_file
    ));
    assert!(matches!(
        ConfinedRoot::open_nofollow(&file_path.join("child")),
        Err(ConfinedPathError::Io(ref err)) if err.kind() == io::ErrorKind::NotADirectory
    ));
    Ok(())
}

#[test]
fn confined_root_enforces_relative_dir_and_intermediate_nofollow() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("confined-root-dirs")?;
    let root_dir = dir.path().join("root");
    let outside_dir = dir.path().join("outside");
    fs::create_dir_all(root_dir.join("nested/sub"))?;
    fs::create_dir_all(&outside_dir)?;

    let nested_file = root_dir.join("nested/sub/note.txt");
    fs::write(&nested_file, b"inside")?;
    symlink(&outside_dir, root_dir.join("escape-dir"))?;
    symlink(root_dir.join("nested"), root_dir.join("internal-dir"))?;

    let root = ConfinedRoot::open(&root_dir)?;
    let expected_nested = resolve_existing_path(&nested_file)?;
    let expected_sub = resolve_existing_path(&root_dir.join("nested/sub"))?;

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
        Err(ConfinedPathError::NotDirectory(ref resolved)) if resolved == &expected_nested
    ));
    assert!(matches!(
        root.resolve_dir_within(&root_dir.join("nested/sub")),
        Err(ConfinedPathError::OutsideRoot)
    ));
    assert!(matches!(
        root.resolve_dir_nofollow(&root_dir.join("nested/sub")),
        Err(ConfinedPathError::OutsideRoot)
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
        root.resolve_dir_nofollow(Path::new("internal-dir/sub")),
        Err(ConfinedPathError::Symlink)
    ));
    assert!(matches!(
        root.resolve_dir_within(Path::new("escape-dir")),
        Err(ConfinedPathError::OutsideRoot)
    ));
    assert!(matches!(
        root.resolve_dir_nofollow(Path::new("nested/sub/note.txt/child")),
        Err(ConfinedPathError::Io(ref err)) if err.kind() == io::ErrorKind::NotADirectory
    ));
    Ok(())
}

#[test]
fn confined_root_enforces_absolute_containment_and_rejects_relative_candidates()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("confined-root-abs")?;
    let root_dir = dir.path().join("root");
    let outside_dir = dir.path().join("outside");
    let alias_root = dir.path().join("root-alias");
    fs::create_dir_all(root_dir.join("nested/sub"))?;
    fs::create_dir_all(&outside_dir)?;
    symlink(&root_dir, &alias_root)?;

    let nested_file = root_dir.join("nested/sub/note.txt");
    let outside_file = outside_dir.join("secret.txt");
    fs::write(&nested_file, b"inside")?;
    fs::write(&outside_file, b"outside")?;
    symlink(root_dir.join("nested"), root_dir.join("internal-dir"))?;

    let root = ConfinedRoot::open(&root_dir)?;
    let expected_nested = resolve_existing_path(&nested_file)?;
    let expected_sub = resolve_existing_path(&root_dir.join("nested/sub"))?;

    assert_eq!(
        root.resolve_existing_absolute(&nested_file)?,
        expected_nested
    );
    assert_eq!(
        root.resolve_existing_absolute_dir(&root_dir.join("nested/sub"))?,
        expected_sub
    );
    assert!(matches!(
        root.resolve_existing_absolute(Path::new("nested/sub/note.txt")),
        Err(ConfinedPathError::OutsideRoot)
    ));
    assert!(matches!(
        root.resolve_existing_absolute_dir(Path::new("nested/sub")),
        Err(ConfinedPathError::OutsideRoot)
    ));
    assert!(matches!(
        root.resolve_existing_absolute(&outside_file),
        Err(ConfinedPathError::OutsideRoot)
    ));

    assert_eq!(
        root.resolve_absolute_dir_nofollow(&root_dir.join("nested/sub"))?,
        expected_sub
    );
    assert_eq!(
        root.resolve_absolute_dir_nofollow(&alias_root.join("nested/sub"))?,
        expected_sub
    );
    assert!(matches!(
        root.resolve_absolute_dir_nofollow(Path::new("nested/sub")),
        Err(ConfinedPathError::OutsideRoot)
    ));
    assert!(matches!(
        root.resolve_absolute_dir_nofollow(&root_dir.join("internal-dir/sub")),
        Err(ConfinedPathError::Symlink)
    ));
    assert!(matches!(
        root.resolve_absolute_dir_nofollow(&alias_root.join("internal-dir/sub")),
        Err(ConfinedPathError::Symlink)
    ));
    assert!(matches!(
        root.resolve_absolute_dir_nofollow(&outside_dir),
        Err(ConfinedPathError::OutsideRoot)
    ));

    assert_eq!(
        root.relative_path_of_absolute(&root_dir.join("nested/sub/note.txt")),
        Some(PathBuf::from("nested/sub/note.txt"))
    );
    assert_eq!(
        root.relative_path_of_absolute(&alias_root.join("nested/sub/note.txt")),
        Some(PathBuf::from("nested/sub/note.txt"))
    );
    assert_eq!(
        root.relative_path_of_absolute(Path::new("nested/sub/note.txt")),
        None
    );
    assert_eq!(root.relative_path_of_absolute(&outside_file), None);
    Ok(())
}

#[test]
fn confined_root_resolves_regular_files_following_internal_symlinks() -> Result<(), Box<dyn Error>>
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
        root.resolve_regular_file(&nested_file),
        Err(ConfinedPathError::OutsideRoot)
    ));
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
    Ok(())
}

#[test]
fn confined_root_regular_file_nofollow_and_open_reject_intermediate_symlinks_and_trailing_slash()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("confined-root-files-nofollow")?;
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
        root.resolve_regular_file_nofollow(Path::new("nested/sub/note.txt"))?,
        expected_nested
    );
    assert!(matches!(
        root.resolve_regular_file_nofollow(&nested_file),
        Err(ConfinedPathError::OutsideRoot)
    ));
    assert!(matches!(
        root.resolve_regular_file_nofollow(Path::new("internal-link.txt")),
        Err(ConfinedPathError::Symlink)
    ));
    assert!(matches!(
        root.resolve_regular_file_nofollow(Path::new("escape-link.txt")),
        Err(ConfinedPathError::Symlink)
    ));
    assert!(matches!(
        root.resolve_regular_file_nofollow(Path::new("internal-dir/sub/note.txt")),
        Err(ConfinedPathError::Symlink)
    ));
    assert!(matches!(
        root.resolve_regular_file_nofollow(Path::new("escape-dir/secret.txt")),
        Err(ConfinedPathError::Symlink)
    ));
    assert!(matches!(
        root.resolve_regular_file_nofollow(Path::new("nested/sub")),
        Err(ConfinedPathError::NotRegular)
    ));
    assert!(matches!(
        root.resolve_regular_file_nofollow(Path::new("nested/sub/note.txt/")),
        Err(ConfinedPathError::NotRegular)
    ));
    assert!(matches!(
        root.resolve_regular_file_nofollow(Path::new("nested/sub/note.txt/child")),
        Err(ConfinedPathError::Io(ref err)) if err.kind() == io::ErrorKind::NotADirectory
    ));

    let (mut opened, meta) = root.open_regular_file_within(Path::new("nested/sub/note.txt"))?;
    let mut text = String::new();
    let bytes = opened.read_to_string(&mut text)?;
    assert_eq!(bytes, "inside".len());
    assert_eq!(meta.len(), "inside".len() as u64);
    assert_eq!(text, "inside");
    assert!(matches!(
        root.open_regular_file_within(Path::new("internal-link.txt")),
        Err(ConfinedOpenError::Symlink)
    ));
    assert!(matches!(
        root.open_regular_file_within(Path::new("internal-dir/sub/note.txt")),
        Err(ConfinedOpenError::Symlink)
    ));
    assert!(matches!(
        root.open_regular_file_within(Path::new("nested/sub/note.txt/")),
        Err(ConfinedOpenError::NotRegular)
    ));
    Ok(())
}

#[test]
fn path_helpers_handle_multilevel_missing_symlinks_bare_names_and_deepest_root()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("path-helpers")?;
    let base = dir.path().join("base");
    let child = base.join("child");
    let sibling = dir.path().join("sibling");
    let file_path = child.join("item.txt");
    let alias_base = dir.path().join("base-alias");
    let link_into_base = dir.path().join("a");
    fs::create_dir_all(&child)?;
    fs::create_dir_all(&sibling)?;
    fs::write(&file_path, b"item")?;
    symlink(&base, &alias_base)?;
    symlink(&child, &link_into_base)?;

    let resolved_base = resolve_existing_path(&base)?;
    assert!(paths_equivalent_with_resolved(
        &base,
        Some(&resolved_base),
        &alias_base
    ));
    assert!(paths_equivalent_with_resolved(
        &dir.path().join("missing-a"),
        None,
        &dir.path().join("missing-a")
    ));
    assert!(!paths_equivalent_with_resolved(&base, None, &alias_base));
    assert!(!paths_equivalent_with_resolved(
        Path::new(""),
        Some(&resolved_base),
        &base
    ));

    let base_root = ConfinedRoot::open(&base)?;
    let child_root = ConfinedRoot::open(&child)?;
    let sibling_root = ConfinedRoot::open(&sibling)?;
    assert!(base_root.contains_or_overlaps(&base));
    assert!(base_root.contains_or_overlaps(&alias_base));
    assert!(base_root.contains_or_overlaps(&child));
    assert!(base_root.contains_or_overlaps(dir.path()));
    assert!(base_root.contains_or_overlaps(&base.join("future-child")));
    assert!(base_root.contains_or_overlaps(&alias_base.join("future-child")));
    assert!(base_root.contains_or_overlaps(&link_into_base.join("b/c")));
    assert!(!base_root.contains_or_overlaps(&sibling));
    assert!(!base_root.contains_or_overlaps(&sibling.join("future/child")));

    assert_eq!(
        resolve_with_existing_parent(&alias_base.join("future-child")),
        Some(resolved_base.join("future-child"))
    );
    assert_eq!(
        resolve_with_existing_parent(&dir.path().join("no-parent/child")),
        None
    );
    assert_eq!(
        resolve_with_existing_parent(Path::new("bare-relative")),
        None
    );

    let resolved_file = resolve_existing_regular_file(&alias_base.join("child/item.txt"))?;
    assert_eq!(resolved_file, resolved_base.join("child/item.txt"));
    assert!(matches!(
        resolve_existing_regular_file(&base),
        Err(ConfinedPathError::NotRegular)
    ));

    let roots = [base_root.clone(), sibling_root, child_root.clone()];
    let Some((deepest_idx, rel)) = find_deepest_containing_root(&roots, &resolved_file) else {
        return Err(io::Error::other("expected deepest containing root").into());
    };
    assert_eq!(&roots[deepest_idx], &child_root);
    assert_eq!(rel, PathBuf::from("item.txt"));
    assert!(find_deepest_containing_root(&roots, Path::new("item.txt")).is_none());
    assert!(find_deepest_containing_root(&roots, &dir.path().join("unrelated.txt")).is_none());

    let missing = dir.path().join("still-missing");
    assert_eq!(resolve_or_keep(alias_base), resolved_base);
    assert_eq!(resolve_or_keep(missing.clone()), missing);
    Ok(())
}

#[test]
fn confined_dir_rejects_symlink_subdir_without_chmod_and_stays_pinned_across_swap()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("confined-dir")?;
    let outside = dir.path().join("outside");
    fs::create_dir_all(&outside)?;
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o755))?;
    fs::write(outside.join("secret.txt"), b"host secret")?;

    let workspace = ConfinedDir::ensure_private(&dir.path().join("workspace"))?;
    symlink(&outside, workspace.as_path().join("attachments"))?;

    let symlink_err = workspace.ensure_private_subdir(OsStr::new("attachments"));
    assert!(matches!(symlink_err, Err(ConfinedPathError::Symlink)));
    let outside_mode = fs::metadata(&outside)?.permissions().mode() & 0o777;
    assert_eq!(outside_mode, 0o755);

    fs::remove_file(workspace.as_path().join("attachments"))?;
    let attachments = workspace.ensure_private_subdir(OsStr::new("attachments"))?;
    let staging = ConfinedDir::ensure_private(&dir.path().join("staging"))?;
    fs::write(staging.as_path().join("note.txt"), b"staged payload")?;

    let moved_aside = workspace.as_path().join("attachments-real");
    fs::rename(workspace.as_path().join("attachments"), &moved_aside)?;
    symlink(&outside, workspace.as_path().join("attachments"))?;

    staging.move_regular_file_non_overwriting(
        OsStr::new("note.txt"),
        &attachments,
        OsStr::new("note.txt"),
    )?;
    assert!(!outside.join("note.txt").exists());
    assert_eq!(fs::read(moved_aside.join("note.txt"))?, b"staged payload");

    fs::write(staging.as_path().join("second.txt"), b"second")?;
    assert!(matches!(
        staging.move_regular_file_non_overwriting(
            OsStr::new("second.txt"),
            &attachments,
            OsStr::new("note.txt"),
        ),
        Err(ConfinedFileMoveError::AlreadyExists)
    ));

    fs::remove_file(moved_aside.join("note.txt"))?;
    symlink(outside.join("secret.txt"), moved_aside.join("note.txt"))?;
    let rollback_symlink = attachments.move_regular_file_replacing(
        OsStr::new("note.txt"),
        &staging,
        OsStr::new("note.txt"),
    );
    assert!(matches!(
        rollback_symlink,
        Err(ConfinedFileMoveError::Symlink)
    ));
    assert!(!staging.as_path().join("note.txt").exists());
    Ok(())
}
