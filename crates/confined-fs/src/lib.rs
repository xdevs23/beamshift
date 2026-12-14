// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod confined;
mod regular_file;

pub use confined::{ConfinedOpenError, copy_dir_confined, open_confined_regular_file};
pub use regular_file::{OpenRegularFileError, open_regular_file};

#[cfg(test)]
mod tests;
