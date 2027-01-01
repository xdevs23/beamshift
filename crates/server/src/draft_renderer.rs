// SPDX-License-Identifier: AGPL-3.0-only

mod cache;
mod capture;
mod cdp;
mod chromium;
mod guard;
mod loopback;
mod states;
#[cfg(test)]
mod tests;
mod types;

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Semaphore;
use tokio::task;

use cache::DraftRenderCache;
use capture::render_layouts;
use chromium::{ChromiumInstance, resolve_chromium_binary};
use loopback::LoopbackDraftServer;
use states::{merge_state_lists, parse_declared_states_from_html};
pub use types::{
    DraftRenderError, DraftRenderLayout, DraftRenderLayoutParseError, DraftRenderRequest,
    DraftRenderTheme, DraftRenderThemeParseError, RenderedDraftBatch, sha256_hex,
};
#[cfg(test)]
pub use types::{RenderedDraftImage, parse_png_dimensions};

const MAX_CONCURRENT_RENDERS: usize = 2;
const RENDER_TIMEOUT_SECS: u64 = 20;

pub trait DraftHtmlRenderer: Send + Sync {
    fn render_html<'a>(
        &'a self,
        request: DraftRenderRequest<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<RenderedDraftBatch, DraftRenderError>> + Send + 'a>>;
}

pub struct ChromiumDraftRenderer {
    cache: DraftRenderCache,
    fonts_dir: Option<PathBuf>,
    chromium_bin: Option<PathBuf>,
    concurrency: Arc<Semaphore>,
    timeout: Duration,
}

impl ChromiumDraftRenderer {
    #[must_use]
    pub fn new(data_dir: &Path, fonts_dir: Option<PathBuf>) -> Self {
        Self {
            cache: DraftRenderCache::new(data_dir),
            fonts_dir,
            chromium_bin: None,
            concurrency: Arc::new(Semaphore::new(MAX_CONCURRENT_RENDERS)),
            timeout: Duration::from_secs(RENDER_TIMEOUT_SECS),
        }
    }

    async fn render_html_inner(
        &self,
        request: DraftRenderRequest<'_>,
    ) -> Result<RenderedDraftBatch, DraftRenderError> {
        let normalized_state = normalize_requested_state(request.state)?;
        let content_sha256 = sha256_hex(request.html_bytes);
        let static_states = parse_declared_states_from_html(request.html_bytes);

        let (cached_states, mut cached_images) = self
            .load_cached_entries(
                &content_sha256,
                &request.layouts,
                request.theme,
                normalized_state.as_deref(),
            )
            .await?;

        if let Some(ref states) = cached_states
            && let Some(ref wanted) = normalized_state
            && !states.iter().any(|candidate| candidate == wanted)
        {
            return Err(DraftRenderError::UnknownState {
                requested: wanted.clone(),
                available: states.clone(),
            });
        }

        let mut missing_layouts: Vec<DraftRenderLayout> = request
            .layouts
            .iter()
            .copied()
            .filter(|layout| !cached_images.contains_key(layout))
            .collect();
        if missing_layouts.is_empty()
            && let Some(states) = cached_states
        {
            return Ok(assemble_ordered_batch(
                &request.layouts,
                &mut cached_images,
                states,
            ));
        }
        if missing_layouts.is_empty()
            && let Some(&first_layout) = request.layouts.first()
        {
            missing_layouts.push(first_layout);
        }

        let fresh = self
            .render_missing_with_chromium(
                &content_sha256,
                request.html_bytes,
                &missing_layouts,
                request.theme,
                normalized_state.as_deref(),
                &static_states,
            )
            .await?;

        let merged_states =
            merge_state_lists(cached_states.unwrap_or_default(), fresh.available_states);
        self.store_cached_entries(&content_sha256, &fresh.renders, &merged_states)
            .await?;

        for image in fresh.renders {
            drop(cached_images.insert(image.layout, image));
        }
        Ok(assemble_ordered_batch(
            &request.layouts,
            &mut cached_images,
            merged_states,
        ))
    }

    async fn load_cached_entries(
        &self,
        content_sha256: &str,
        layouts: &[DraftRenderLayout],
        theme: DraftRenderTheme,
        state: Option<&str>,
    ) -> Result<
        (
            Option<Vec<String>>,
            HashMap<DraftRenderLayout, types::RenderedDraftImage>,
        ),
        DraftRenderError,
    > {
        let cache = self.cache.clone();
        let sha = content_sha256.to_owned();
        let layouts = layouts.to_vec();
        let state = state.map(ToOwned::to_owned);
        task::spawn_blocking(move || {
            let states = cache.read_states(&sha)?;
            let mut images = HashMap::with_capacity(layouts.len());
            for layout in layouts {
                if let Some(image) = cache.read_image(&sha, layout, theme, state.as_deref())? {
                    drop(images.insert(layout, image));
                }
            }
            Ok::<_, std::io::Error>((states, images))
        })
        .await
        .map_err(|err| DraftRenderError::CacheIo(std::io::Error::other(err)))?
        .map_err(DraftRenderError::CacheIo)
    }

    async fn render_missing_with_chromium(
        &self,
        content_sha256: &str,
        html_bytes: &[u8],
        missing_layouts: &[DraftRenderLayout],
        theme: DraftRenderTheme,
        state: Option<&str>,
        static_states: &[String],
    ) -> Result<RenderedDraftBatch, DraftRenderError> {
        let chromium_bin = resolve_chromium_binary(self.chromium_bin.as_deref())
            .ok_or(DraftRenderError::ChromiumNotFound)?;
        let permit = self
            .concurrency
            .acquire()
            .await
            .map_err(|_| DraftRenderError::SemaphoreClosed)?;

        let html_owned = html_bytes.to_vec();
        let fonts_dir = self.fonts_dir.clone();
        let timeout_secs = self.timeout.as_secs();
        let render_result = tokio::time::timeout(self.timeout, async {
            let server = LoopbackDraftServer::start(html_owned, fonts_dir).await?;
            let draft_url = server.draft_url();
            let allowed_port = server.port();
            let browser = ChromiumInstance::launch(&chromium_bin).await?;
            let outcome = render_layouts(
                browser.client(),
                &draft_url,
                allowed_port,
                missing_layouts,
                theme,
                state,
                static_states,
            )
            .await;
            browser.shutdown().await;
            server.shutdown().await;
            outcome
        })
        .await;
        drop(permit);

        match render_result {
            Ok(Ok(batch)) => Ok(batch),
            Ok(Err(DraftRenderError::UnknownState {
                requested,
                available,
            })) => {
                let cache = self.cache.clone();
                let sha = content_sha256.to_owned();
                let states_to_store = available.clone();
                drop(
                    task::spawn_blocking(move || cache.write_states(&sha, &states_to_store)).await,
                );
                Err(DraftRenderError::UnknownState {
                    requested,
                    available,
                })
            }
            Ok(Err(err)) => Err(err),
            Err(_) => Err(DraftRenderError::TimedOut { timeout_secs }),
        }
    }

    async fn store_cached_entries(
        &self,
        content_sha256: &str,
        images: &[types::RenderedDraftImage],
        states: &[String],
    ) -> Result<(), DraftRenderError> {
        let cache = self.cache.clone();
        let sha = content_sha256.to_owned();
        let images_to_store = images.to_vec();
        let states_to_store = states.to_vec();
        task::spawn_blocking(move || {
            for image in &images_to_store {
                cache.write_image(&sha, image)?;
            }
            cache.write_states(&sha, &states_to_store)?;
            Ok::<_, std::io::Error>(())
        })
        .await
        .map_err(|err| DraftRenderError::CacheIo(std::io::Error::other(err)))?
        .map_err(DraftRenderError::CacheIo)
    }
}

fn normalize_requested_state(state: Option<&str>) -> Result<Option<String>, DraftRenderError> {
    match state {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Err(DraftRenderError::BlankState)
            } else {
                Ok(Some(trimmed.to_owned()))
            }
        }
        None => Ok(None),
    }
}

fn assemble_ordered_batch(
    layouts: &[DraftRenderLayout],
    images: &mut HashMap<DraftRenderLayout, types::RenderedDraftImage>,
    available_states: Vec<String>,
) -> RenderedDraftBatch {
    let renders = layouts
        .iter()
        .filter_map(|layout| images.remove(layout))
        .collect();
    RenderedDraftBatch {
        renders,
        available_states,
    }
}

impl DraftHtmlRenderer for ChromiumDraftRenderer {
    fn render_html<'a>(
        &'a self,
        request: DraftRenderRequest<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<RenderedDraftBatch, DraftRenderError>> + Send + 'a>>
    {
        Box::pin(self.render_html_inner(request))
    }
}
