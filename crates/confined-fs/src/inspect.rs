// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::time::Instant;

use nix::errno::Errno;
use nix::fcntl::AtFlags;
use nix::sys::stat::{SFlag, fstatat};

use crate::confined::proc_fd_path;
use crate::dir::{ConfinedDir, is_single_normal_name};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfinedEntryKind {
    Directory,
    File,
    Symlink,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfinedEntryStat {
    pub kind: ConfinedEntryKind,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfinedDirEntry {
    pub name: OsString,
    pub kind: ConfinedEntryKind,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfinedListStop {
    Complete,
    EntryCapReached,
    DeadlineExceeded,
}

impl ConfinedDir {
    pub fn stat_entry_nofollow(
        &self,
        name: &OsStr,
    ) -> Result<Option<ConfinedEntryStat>, io::Error> {
        if !is_single_normal_name(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "entry name is not a single path segment",
            ));
        }
        let stat = match fstatat(Some(self.raw_fd()), name, AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(Errno::ENOENT) => return Ok(None),
            Err(errno) => return Err(io::Error::from(errno)),
        };
        let file_type = stat.st_mode & SFlag::S_IFMT.bits();
        let kind = if file_type == SFlag::S_IFDIR.bits() {
            ConfinedEntryKind::Directory
        } else if file_type == SFlag::S_IFREG.bits() {
            ConfinedEntryKind::File
        } else if file_type == SFlag::S_IFLNK.bits() {
            ConfinedEntryKind::Symlink
        } else {
            ConfinedEntryKind::Other
        };
        let size_bytes = u64::try_from(stat.st_size).unwrap_or(0);
        Ok(Some(ConfinedEntryStat { kind, size_bytes }))
    }

    pub fn list_entries_nofollow(&self) -> Result<Vec<ConfinedDirEntry>, io::Error> {
        let names = self.list_entry_names()?;
        let mut entries = Vec::with_capacity(names.len());
        for name in names {
            if let Some(stat) = self.stat_entry_nofollow(&name)? {
                entries.push(ConfinedDirEntry {
                    name,
                    kind: stat.kind,
                    size_bytes: stat.size_bytes,
                });
            }
        }
        Ok(entries)
    }

    pub fn list_entries_nofollow_bounded(
        &self,
        max_entries: usize,
        deadline: Instant,
    ) -> Result<(Vec<ConfinedDirEntry>, ConfinedListStop), io::Error> {
        if Instant::now() >= deadline {
            return Ok((Vec::new(), ConfinedListStop::DeadlineExceeded));
        }
        let mut entries = Vec::new();
        let mut seen = 0_usize;
        for entry_res in fs::read_dir(proc_fd_path(self.raw_fd()))? {
            if seen.is_multiple_of(64) && Instant::now() >= deadline {
                return Ok((entries, ConfinedListStop::DeadlineExceeded));
            }
            let name = entry_res?.file_name();
            seen = seen.saturating_add(1);
            if entries.len() >= max_entries {
                return Ok((entries, ConfinedListStop::EntryCapReached));
            }
            if let Some(stat) = self.stat_entry_nofollow(&name)? {
                entries.push(ConfinedDirEntry {
                    name,
                    kind: stat.kind,
                    size_bytes: stat.size_bytes,
                });
            }
        }
        Ok((entries, ConfinedListStop::Complete))
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::ffi::OsStr;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::time::{Duration, Instant};

    use crate::{ConfinedDir, ConfinedEntryKind, ConfinedListStop};

    #[test]
    fn list_entries_nofollow_classifies_dir_file_and_symlink_without_following()
    -> Result<(), Box<dyn Error>> {
        let base =
            std::env::temp_dir().join(format!("beamshift-confined-inspect-{}", std::process::id()));
        if base.exists() {
            fs::remove_dir_all(&base)?;
        }
        let root = base.join("root");
        let outside = base.join("outside");
        fs::create_dir_all(root.join("sub"))?;
        fs::create_dir_all(&outside)?;
        fs::write(root.join("file.txt"), "hello")?;
        fs::write(outside.join("secret.txt"), "secret")?;
        symlink(&outside, root.join("link_dir"))?;
        symlink(outside.join("secret.txt"), root.join("link_file"))?;

        let dir = ConfinedDir::open_nofollow(&root)?;
        let entries = dir.list_entries_nofollow()?;
        let find_kind = |name: &str| {
            entries
                .iter()
                .find(|e| e.name == OsStr::new(name))
                .map(|e| (e.kind, e.size_bytes))
        };
        assert_eq!(
            find_kind("sub").map(|v| v.0),
            Some(ConfinedEntryKind::Directory)
        );
        assert_eq!(find_kind("file.txt"), Some((ConfinedEntryKind::File, 5)));
        assert_eq!(
            find_kind("link_dir").map(|v| v.0),
            Some(ConfinedEntryKind::Symlink)
        );
        assert_eq!(
            find_kind("link_file").map(|v| v.0),
            Some(ConfinedEntryKind::Symlink)
        );
        assert_eq!(dir.stat_entry_nofollow(OsStr::new("missing"))?, None);
        assert!(dir.stat_entry_nofollow(OsStr::new("../outside")).is_err());

        fs::remove_dir_all(&base)?;
        Ok(())
    }

    #[test]
    fn list_entries_nofollow_bounded_enforces_entry_cap_and_deadline() -> Result<(), Box<dyn Error>>
    {
        let base = std::env::temp_dir().join(format!(
            "beamshift-confined-inspect-bounded-{}",
            std::process::id()
        ));
        if base.exists() {
            fs::remove_dir_all(&base)?;
        }
        fs::create_dir_all(&base)?;
        for idx in 0..10 {
            fs::write(base.join(format!("item_{idx:02}.txt")), "x")?;
        }

        let dir = ConfinedDir::open_nofollow(&base)?;
        let future = Instant::now() + Duration::from_secs(10);

        let (capped, stop_cap) = dir.list_entries_nofollow_bounded(4, future)?;
        assert_eq!(stop_cap, ConfinedListStop::EntryCapReached);
        assert_eq!(capped.len(), 4);

        let (zero_cap, stop_zero) = dir.list_entries_nofollow_bounded(0, future)?;
        assert_eq!(stop_zero, ConfinedListStop::EntryCapReached);
        assert!(zero_cap.is_empty());

        let (exact, stop_exact) = dir.list_entries_nofollow_bounded(10, future)?;
        assert_eq!(stop_exact, ConfinedListStop::Complete);
        assert_eq!(exact.len(), 10);

        let past = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .unwrap_or_else(Instant::now);
        let (expired, stop_expired) = dir.list_entries_nofollow_bounded(10, past)?;
        assert_eq!(stop_expired, ConfinedListStop::DeadlineExceeded);
        assert!(expired.is_empty());

        let empty_dir = base.join("empty");
        fs::create_dir_all(&empty_dir)?;
        let confined_empty = ConfinedDir::open_nofollow(&empty_dir)?;
        let (none, stop_empty) = confined_empty.list_entries_nofollow_bounded(0, future)?;
        assert_eq!(stop_empty, ConfinedListStop::Complete);
        assert!(none.is_empty());

        fs::remove_dir_all(&base)?;
        Ok(())
    }
}
