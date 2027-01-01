// SPDX-License-Identifier: AGPL-3.0-only

use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use beamshift_contracts::MAX_INLINE_IMAGE_BYTES;
use rustix::fs::{AtFlags, CWD, Timespec, Timestamps, UTIME_NOW, utimensat};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::states::normalize_state_list;
use super::types::{
    DraftRenderLayout, DraftRenderTheme, RenderedDraftImage, parse_png_dimensions, sha256_hex,
};

const DRAFT_RENDERS_DIR_NAME: &str = "draft-renders";
const RENDERER_CACHE_SALT: &str = "beamshift-draft-renderer-v1";
pub(crate) const MAX_CACHED_DRAFT_DIRS: usize = 128;

#[derive(Serialize, Deserialize)]
struct CachedStatesFile {
    available_states: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct DraftRenderCache {
    root: PathBuf,
}

impl DraftRenderCache {
    #[must_use]
    pub fn new(data_dir: &Path) -> Self {
        Self {
            root: data_dir.join(DRAFT_RENDERS_DIR_NAME),
        }
    }

    #[must_use]
    pub fn content_dir(&self, content_sha256: &str) -> PathBuf {
        self.root.join(content_sha256)
    }

    #[must_use]
    pub fn state_cache_hash(state: Option<&str>) -> String {
        let mut input = String::from(RENDERER_CACHE_SALT);
        input.push('\0');
        match state {
            Some(name) => {
                input.push_str("state:");
                input.push_str(name);
            }
            None => input.push_str("default"),
        }
        let full = sha256_hex(input.as_bytes());
        full[..16].to_owned()
    }

    #[must_use]
    pub fn image_path(
        &self,
        content_sha256: &str,
        layout: DraftRenderLayout,
        theme: DraftRenderTheme,
        state: Option<&str>,
    ) -> PathBuf {
        let state_hash = Self::state_cache_hash(state);
        self.content_dir(content_sha256).join(format!(
            "{}-{}-{state_hash}.png",
            layout.as_str(),
            theme.as_str(),
        ))
    }

    #[must_use]
    pub fn states_path(
        &self,
        content_sha256: &str,
        layout: DraftRenderLayout,
        theme: DraftRenderTheme,
    ) -> PathBuf {
        self.content_dir(content_sha256).join(format!(
            "states-{}-{}-v1.json",
            layout.as_str(),
            theme.as_str(),
        ))
    }

    pub fn read_image(
        &self,
        content_sha256: &str,
        layout: DraftRenderLayout,
        theme: DraftRenderTheme,
        state: Option<&str>,
    ) -> io::Result<Option<RenderedDraftImage>> {
        let path = self.image_path(content_sha256, layout, theme, state);
        let meta = match fs::metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        if meta.len() > MAX_INLINE_IMAGE_BYTES {
            return Ok(None);
        }
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        if u64::try_from(bytes.len()).map_or(true, |len| len > MAX_INLINE_IMAGE_BYTES) {
            return Ok(None);
        }
        let Some((width, height)) = parse_png_dimensions(&bytes) else {
            return Ok(None);
        };
        touch_dir_mtime(&self.content_dir(content_sha256));
        Ok(Some(RenderedDraftImage {
            layout,
            theme,
            state: state.map(ToOwned::to_owned),
            width,
            height,
            png_bytes: bytes,
        }))
    }

    pub fn write_image(&self, content_sha256: &str, image: &RenderedDraftImage) -> io::Result<()> {
        let png_len = u64::try_from(image.png_bytes.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "PNG length exceeds u64"))?;
        if png_len > MAX_INLINE_IMAGE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "rendered PNG exceeds inline image limit",
            ));
        }
        let dir = self.content_dir(content_sha256);
        ensure_private_dir(&dir)?;
        let target = self.image_path(
            content_sha256,
            image.layout,
            image.theme,
            image.state.as_deref(),
        );
        atomic_write_file(&dir, &target, &image.png_bytes)?;
        touch_dir_mtime(&dir);
        self.evict_stale_dirs(content_sha256);
        Ok(())
    }

    pub fn read_states(
        &self,
        content_sha256: &str,
        layout: DraftRenderLayout,
        theme: DraftRenderTheme,
    ) -> io::Result<Option<Vec<String>>> {
        let path = self.states_path(content_sha256, layout, theme);
        let raw = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        let Ok(parsed) = serde_json::from_slice::<CachedStatesFile>(&raw) else {
            return Ok(None);
        };
        touch_dir_mtime(&self.content_dir(content_sha256));
        Ok(Some(normalize_state_list(parsed.available_states)))
    }

    pub fn write_states(
        &self,
        content_sha256: &str,
        layout: DraftRenderLayout,
        theme: DraftRenderTheme,
        states: &[String],
    ) -> io::Result<()> {
        let dir = self.content_dir(content_sha256);
        ensure_private_dir(&dir)?;
        let target = self.states_path(content_sha256, layout, theme);
        let payload = serde_json::to_vec(&CachedStatesFile {
            available_states: states.to_vec(),
        })
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        atomic_write_file(&dir, &target, &payload)?;
        touch_dir_mtime(&dir);
        self.evict_stale_dirs(content_sha256);
        Ok(())
    }

    fn evict_stale_dirs(&self, keep_dir_name: &str) {
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(err) => {
                if err.kind() != io::ErrorKind::NotFound {
                    tracing::warn!(
                        path = %self.root.display(),
                        %err,
                        "failed to list draft render cache directories for eviction"
                    );
                }
                return;
            }
        };

        let mut dirs: Vec<(SystemTime, String, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
            dirs.push((mtime, name, path));
        }

        if dirs.len() <= MAX_CACHED_DRAFT_DIRS {
            return;
        }
        dirs.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));

        let mut remaining = dirs.len();
        for (_, name, path) in dirs {
            if remaining <= MAX_CACHED_DRAFT_DIRS {
                break;
            }
            if name == keep_dir_name {
                continue;
            }
            if let Err(err) = fs::remove_dir_all(&path)
                && err.kind() != io::ErrorKind::NotFound
            {
                tracing::warn!(
                    path = %path.display(),
                    %err,
                    "failed to evict stale draft render cache directory"
                );
                continue;
            }
            remaining -= 1;
        }
    }
}

fn touch_dir_mtime(dir: &Path) {
    let now = Timespec {
        tv_sec: 0,
        tv_nsec: UTIME_NOW,
    };
    let timestamps = Timestamps {
        last_access: now,
        last_modification: now,
    };
    if let Err(err) = utimensat(CWD, dir, &timestamps, AtFlags::empty()) {
        tracing::debug!(path = %dir.display(), %err, "failed to update draft cache mtime");
    }
}

struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed
            && let Err(err) = fs::remove_file(&self.path)
            && err.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(
                path = %self.path.display(),
                %err,
                "failed to remove temporary draft render cache file"
            );
        }
    }
}

fn ensure_private_dir(path: &Path) -> io::Result<()> {
    if path.exists() {
        return Ok(());
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        ensure_private_dir(parent)?;
    }
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(err),
    }
}

fn atomic_write_file(dir: &Path, target: &Path, bytes: &[u8]) -> io::Result<()> {
    let temp_path = dir.join(format!(".tmp-{}", Uuid::new_v4()));
    let mut guard = TempFileGuard::new(temp_path.clone());
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp_path)?;
    file.write_all(bytes)?;
    file.sync_data()?;
    drop(file);
    fs::rename(&temp_path, target)?;
    guard.disarm();
    Ok(())
}
