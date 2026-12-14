// SPDX-License-Identifier: AGPL-3.0-only

use std::io;
use std::path::PathBuf;

use tokio::task;

use crate::confined_fs::copy_dir_confined;

/// # Errors
pub(super) async fn copy_session_dir(src: PathBuf, dst: PathBuf) -> Result<(), io::Error> {
    task::spawn_blocking(move || copy_dir_confined(&src, &dst))
        .await
        .map_err(io::Error::other)?
}
