// SPDX-License-Identifier: AGPL-3.0-only

#[cfg(target_os = "linux")]
#[tokio::test]
async fn ensure_watching_retries_after_initial_start_failure()
-> Result<(), Box<dyn std::error::Error>> {
    use std::fs;

    use uuid::Uuid;

    use crate::transcript_tail::TRANSCRIPT_FILE_NAME;

    use super::TranscriptWatcher;

    let dir = std::env::temp_dir().join(format!("beamshift-agy-watch-retry-{}", Uuid::new_v4()));
    let logs_dir = dir.join(".system_generated/logs");
    fs::create_dir_all(&logs_dir)?;

    let mut watcher = TranscriptWatcher {
        logs_dir: Some(logs_dir.clone()),
        inner: None,
    };
    assert!(!watcher.is_active());
    assert!(watcher.ensure_watching());
    assert!(watcher.is_active());

    fs::write(logs_dir.join(TRANSCRIPT_FILE_NAME), "{}\n")?;
    assert!(watcher.wait_for_change().await);

    drop(watcher);
    fs::remove_dir_all(&dir)?;
    Ok(())
}
