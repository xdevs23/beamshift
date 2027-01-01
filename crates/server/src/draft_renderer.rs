// SPDX-License-Identifier: AGPL-3.0-only

mod cache;
mod capture;
mod cdp;
#[cfg(test)]
mod cdp_guard_tests;
mod chromium;
mod guard;
mod loopback;
mod scripts;
mod states;
#[cfg(test)]
mod tests;
mod types;

use std::collections::HashMap;
use std::error::Error;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use beamshift_contracts::MAX_INLINE_IMAGE_BYTES;
use tokio::sync::Semaphore;
use tokio::task;
use tokio::time::Instant;

use cache::DraftRenderCache;
use capture::{LayoutRenderOutcome, render_layouts};
use chromium::{ChromiumInstance, resolve_chromium_binary};
use loopback::LoopbackDraftServer;
pub use states::normalize_requested_state;
use states::{merge_state_lists, parse_declared_states_from_html};
pub use types::{
    DraftRenderError, DraftRenderLayout, DraftRenderLayoutParseError, DraftRenderRequest,
    DraftRenderTheme, DraftRenderThemeParseError, MAX_HTML_DRAFT_BYTES, RenderedDraftBatch,
    sha256_hex,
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

struct LoadedCacheSnapshot {
    states_by_layout: HashMap<DraftRenderLayout, Vec<String>>,
    images: HashMap<DraftRenderLayout, types::RenderedDraftImage>,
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
        let html_len = u64::try_from(request.html_bytes.len()).map_err(|_| {
            DraftRenderError::HtmlOversized {
                size_bytes: u64::MAX,
            }
        })?;
        if html_len > MAX_HTML_DRAFT_BYTES {
            return Err(DraftRenderError::HtmlOversized {
                size_bytes: html_len,
            });
        }

        let normalized_state = normalize_requested_state(request.state)?;
        let content_sha256 = sha256_hex(request.html_bytes);
        let static_states = parse_declared_states_from_html(request.html_bytes);

        let mut cached = self
            .load_cached_entries(
                &content_sha256,
                &request.layouts,
                request.theme,
                normalized_state.as_deref(),
            )
            .await?;

        let all_states_cached = request
            .layouts
            .iter()
            .all(|layout| cached.states_by_layout.contains_key(layout));
        let cached_merged_states =
            collect_ordered_states(&request.layouts, &cached.states_by_layout);

        if all_states_cached
            && let Some(ref wanted) = normalized_state
            && !cached_merged_states
                .iter()
                .any(|candidate| candidate == wanted)
        {
            return Err(DraftRenderError::UnknownState {
                requested: wanted.clone(),
                available: cached_merged_states,
            });
        }

        let missing_layouts: Vec<DraftRenderLayout> = request
            .layouts
            .iter()
            .copied()
            .filter(|layout| {
                !cached.images.contains_key(layout) || !cached.states_by_layout.contains_key(layout)
            })
            .collect();
        if missing_layouts.is_empty() {
            return Ok(assemble_ordered_batch(
                &request.layouts,
                &mut cached.images,
                cached_merged_states,
            ));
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

        let entries = merge_and_validate_fresh_outcomes(fresh, &mut cached)?;

        self.store_cached_entries(
            &content_sha256,
            request.theme,
            &entries.images,
            &entries.states_by_layout,
        )
        .await?;

        let merged_states = collect_ordered_states(&request.layouts, &cached.states_by_layout);
        Ok(assemble_ordered_batch(
            &request.layouts,
            &mut cached.images,
            merged_states,
        ))
    }

    async fn load_cached_entries(
        &self,
        content_sha256: &str,
        layouts: &[DraftRenderLayout],
        theme: DraftRenderTheme,
        state: Option<&str>,
    ) -> Result<LoadedCacheSnapshot, DraftRenderError> {
        let cache = self.cache.clone();
        let sha = content_sha256.to_owned();
        let layouts = layouts.to_vec();
        let state = state.map(ToOwned::to_owned);
        task::spawn_blocking(move || {
            let mut states_by_layout = HashMap::with_capacity(layouts.len());
            let mut images = HashMap::with_capacity(layouts.len());
            for layout in layouts {
                if let Some(states) = cache.read_states(&sha, layout, theme)? {
                    drop(states_by_layout.insert(layout, states));
                }
                if let Some(image) = cache.read_image(&sha, layout, theme, state.as_deref())? {
                    drop(images.insert(layout, image));
                }
            }
            Ok::<_, std::io::Error>(LoadedCacheSnapshot {
                states_by_layout,
                images,
            })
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
    ) -> Result<Vec<LayoutRenderOutcome>, DraftRenderError> {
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
        let deadline = Instant::now() + self.timeout;

        let server = match tokio::time::timeout_at(
            deadline,
            LoopbackDraftServer::start(html_owned, fonts_dir),
        )
        .await
        {
            Ok(Ok(server)) => server,
            Ok(Err(err)) => {
                drop(permit);
                return Err(err);
            }
            Err(_) => {
                drop(permit);
                return Err(DraftRenderError::TimedOut { timeout_secs });
            }
        };

        let draft_url = server.draft_url();
        let allowed_port = server.port();
        let browser = match tokio::time::timeout_at(
            deadline,
            ChromiumInstance::launch(&chromium_bin),
        )
        .await
        {
            Ok(Ok(browser)) => browser,
            Ok(Err(err)) => {
                server.shutdown().await;
                drop(permit);
                return Err(err);
            }
            Err(_) => {
                server.shutdown().await;
                drop(permit);
                return Err(DraftRenderError::TimedOut { timeout_secs });
            }
        };

        let render_result = tokio::time::timeout_at(
            deadline,
            render_layouts(
                browser.client(),
                &draft_url,
                allowed_port,
                missing_layouts,
                theme,
                state,
                static_states,
            ),
        )
        .await;

        browser.shutdown().await;
        server.shutdown().await;
        drop(permit);

        match render_result {
            Ok(Ok(outcomes)) => Ok(outcomes),
            Ok(Err(DraftRenderError::UnknownState {
                requested,
                available,
            })) => {
                if let Some(&first_layout) = missing_layouts.first() {
                    let cache = self.cache.clone();
                    let sha = content_sha256.to_owned();
                    let states_to_store = available.clone();
                    drop(
                        task::spawn_blocking(move || {
                            cache.write_states(&sha, first_layout, theme, &states_to_store)
                        })
                        .await,
                    );
                }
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
        theme: DraftRenderTheme,
        images: &[types::RenderedDraftImage],
        states_by_layout: &[(DraftRenderLayout, Vec<String>)],
    ) -> Result<(), DraftRenderError> {
        let cache = self.cache.clone();
        let sha = content_sha256.to_owned();
        let images_to_store = images.to_vec();
        let states_to_store = states_by_layout.to_vec();
        task::spawn_blocking(move || {
            for image in &images_to_store {
                cache.write_image(&sha, image)?;
            }
            for (layout, states) in &states_to_store {
                cache.write_states(&sha, *layout, theme, states)?;
            }
            Ok::<_, std::io::Error>(())
        })
        .await
        .map_err(|err| DraftRenderError::CacheIo(std::io::Error::other(err)))?
        .map_err(DraftRenderError::CacheIo)
    }
}

struct FreshCacheEntries {
    images: Vec<types::RenderedDraftImage>,
    states_by_layout: Vec<(DraftRenderLayout, Vec<String>)>,
}

fn merge_and_validate_fresh_outcomes(
    fresh: Vec<LayoutRenderOutcome>,
    cached: &mut LoadedCacheSnapshot,
) -> Result<FreshCacheEntries, DraftRenderError> {
    for outcome in &fresh {
        let png_len = u64::try_from(outcome.image.png_bytes.len())
            .map_err(|_| DraftRenderError::InvalidPng)?;
        if png_len > MAX_INLINE_IMAGE_BYTES {
            return Err(DraftRenderError::ImageOversized {
                layout: outcome.image.layout,
                size_bytes: png_len,
            });
        }
    }

    let mut states_by_layout = Vec::with_capacity(fresh.len());
    let mut images = Vec::with_capacity(fresh.len());
    for outcome in fresh {
        let layout = outcome.image.layout;
        let merged_for_layout = merge_state_lists(
            cached
                .states_by_layout
                .get(&layout)
                .cloned()
                .unwrap_or_default(),
            outcome.available_states,
        );
        drop(
            cached
                .states_by_layout
                .insert(layout, merged_for_layout.clone()),
        );
        states_by_layout.push((layout, merged_for_layout));
        images.push(outcome.image.clone());
        drop(cached.images.insert(layout, outcome.image));
    }
    Ok(FreshCacheEntries {
        images,
        states_by_layout,
    })
}

fn collect_ordered_states(
    layouts: &[DraftRenderLayout],
    states_by_layout: &HashMap<DraftRenderLayout, Vec<String>>,
) -> Vec<String> {
    let mut merged = Vec::new();
    for layout in layouts {
        if let Some(states) = states_by_layout.get(layout) {
            merged = merge_state_lists(merged, states.clone());
        }
    }
    merged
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
        Box::pin(async move {
            let result = self.render_html_inner(request).await;
            if let Err(ref err) = result
                && !matches!(
                    err,
                    DraftRenderError::UnknownState { .. } | DraftRenderError::BlankState
                )
            {
                tracing::warn!(error = err as &dyn Error, "HTML draft renderer failed");
            }
            result
        })
    }
}
