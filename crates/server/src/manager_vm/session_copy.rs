// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::io;
use std::path::PathBuf;

use beamshift_confined_fs::copy_dir_confined;
use tokio::task;
use tokio_util::sync::CancellationToken;
use tracing::warn;

pub(super) async fn copy_session_dir(
    src: PathBuf,
    dst: PathBuf,
    cancel: CancellationToken,
) -> Result<(), io::Error> {
    task::spawn_blocking(move || {
        remove_dir_if_exists(&dst);
        let outcome = copy_dir_confined(&src, &dst, &|| cancel.is_cancelled());
        if outcome.is_err() {
            remove_dir_if_exists(&dst);
        }
        outcome
    })
    .await
    .map_err(io::Error::other)?
}

fn remove_dir_if_exists(path: &PathBuf) {
    if let Err(err) = fs::remove_dir_all(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        warn!(
            path = %path.display(),
            %err,
            "failed to remove manager session directory"
        );
    }
}
