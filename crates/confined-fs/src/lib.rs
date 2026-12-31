// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod confined;
mod dir;
mod inspect;
mod regular_file;
mod root;

pub use confined::{ConfinedOpenError, copy_dir_confined, open_confined_regular_file};
pub use dir::{ConfinedDir, ConfinedFileMoveError};
pub use inspect::{ConfinedDirEntry, ConfinedEntryKind, ConfinedEntryStat, ConfinedListStop};
pub use regular_file::{OpenRegularFileError, open_regular_file};
pub use root::{
    ConfinedPathError, ConfinedRoot, find_deepest_containing_root, paths_equivalent_with_resolved,
    resolve_existing_path, resolve_existing_regular_file, resolve_or_keep,
    resolve_with_existing_parent,
};

#[cfg(test)]
mod tests;
