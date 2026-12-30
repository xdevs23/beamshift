// SPDX-License-Identifier: AGPL-3.0-only

#[cfg(test)]
mod tests;
mod validate;

use std::collections::HashMap;
use std::error::Error;
use std::fmt;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::header::{
    ACCEPT, CACHE_CONTROL, CONNECTION, CONTENT_SECURITY_POLICY, CONTENT_TYPE, HOST, LOCATION,
    REFERRER_POLICY, USER_AGENT, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderValue, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use beamshift_actor::lock_unpoison;
use bytes::{Bytes, BytesMut};
use http_body_util::{BodyExt, Empty};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use serde::Deserialize;
use tokio::net::{TcpStream, lookup_host};
use tokio::sync::watch;
use tokio_rustls::TlsConnector;
use tracing::debug;

use crate::auth::AuthenticatedSession;
use crate::routes::ServerContext;

use self::validate::{
    FetchScheme, ValidatedTarget, is_public_routable_ip, normalize_favicon_host,
    parse_redirect_target, sniff_favicon_content_type,
};

const MAX_FAVICON_BYTES: usize = 256 * 1024;
const MAX_REDIRECTS: usize = 3;
const MAX_CACHE_ENTRIES: usize = 256;
const CACHE_HIT_TTL: Duration = Duration::from_hours(24);
const CACHE_MISS_TTL: Duration = Duration::from_mins(15);

#[derive(Debug, Deserialize)]
pub struct FaviconQuery {
    pub host: Option<String>,
}

#[derive(Clone)]
enum CachedFaviconEntry {
    Found {
        bytes: Bytes,
        content_type: &'static str,
        cached_at: Instant,
    },
    Missing {
        cached_at: Instant,
    },
}

impl CachedFaviconEntry {
    fn is_fresh(&self, now: Instant) -> bool {
        match self {
            Self::Found { cached_at, .. } => {
                now.saturating_duration_since(*cached_at) < CACHE_HIT_TTL
            }
            Self::Missing { cached_at } => {
                now.saturating_duration_since(*cached_at) < CACHE_MISS_TTL
            }
        }
    }

    const fn cached_at(&self) -> Instant {
        match self {
            Self::Found { cached_at, .. } | Self::Missing { cached_at } => *cached_at,
        }
    }
}

#[derive(Debug)]
pub enum FaviconInitError {
    TlsConfig { source: rustls::Error },
}

impl fmt::Display for FaviconInitError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TlsConfig { source } => {
                write!(
                    formatter,
                    "failed to initialize favicon TLS client: {source}"
                )
            }
        }
    }
}

impl Error for FaviconInitError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::TlsConfig { source } => Some(source),
        }
    }
}

enum InFlightSlot {
    Leader(watch::Sender<Option<CachedFaviconEntry>>),
    Follower(watch::Receiver<Option<CachedFaviconEntry>>),
}

struct InFlightGuard<'a> {
    cache: &'a FaviconCache,
    host: String,
    active: bool,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut in_flight = lock_unpoison(&self.cache.in_flight);
            drop(in_flight.remove(&self.host));
        }
    }
}

pub struct FaviconCache {
    entries: Mutex<HashMap<String, CachedFaviconEntry>>,
    in_flight: Mutex<HashMap<String, watch::Receiver<Option<CachedFaviconEntry>>>>,
    tls_config: Arc<ClientConfig>,
}

impl FaviconCache {
    pub fn new() -> Result<Self, FaviconInitError> {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let tls_config =
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .map_err(|source| FaviconInitError::TlsConfig { source })?
                .with_root_certificates(roots)
                .with_no_client_auth();
        Ok(Self {
            entries: Mutex::new(HashMap::new()),
            in_flight: Mutex::new(HashMap::new()),
            tls_config: Arc::new(tls_config),
        })
    }

    fn acquire_in_flight(&self, host: &str) -> InFlightSlot {
        let mut map = lock_unpoison(&self.in_flight);
        if let Some(rx) = map.get(host) {
            return InFlightSlot::Follower(rx.clone());
        }
        let (tx, rx) = watch::channel(None);
        drop(map.insert(host.to_owned(), rx));
        InFlightSlot::Leader(tx)
    }

    fn get(&self, host: &str) -> Option<CachedFaviconEntry> {
        let now = Instant::now();
        let mut map = lock_unpoison(&self.entries);
        let entry = map.get(host)?;
        if entry.is_fresh(now) {
            Some(entry.clone())
        } else {
            drop(map.remove(host));
            None
        }
    }

    fn insert(&self, host: String, entry: CachedFaviconEntry) {
        let now = Instant::now();
        let mut map = lock_unpoison(&self.entries);
        map.retain(|_, existing| existing.is_fresh(now));
        if map.len() >= MAX_CACHE_ENTRIES
            && let Some(oldest_key) = map
                .iter()
                .min_by_key(|(_, val)| val.cached_at())
                .map(|(key, _)| key.clone())
        {
            drop(map.remove(&oldest_key));
        }
        drop(map.insert(host, entry));
    }
}

async fn resolve_public_addr(host: &str, port: u16) -> Option<SocketAddr> {
    let addrs: Vec<SocketAddr> = lookup_host((host, port)).await.ok()?.collect();
    if addrs.is_empty() {
        return None;
    }
    if !addrs.iter().all(|addr| is_public_routable_ip(addr.ip())) {
        return None;
    }
    addrs.into_iter().next()
}

enum SingleFetchOutcome {
    Ok(Bytes),
    Redirect(ValidatedTarget),
    Miss,
}

async fn fetch_single_target(
    target: &ValidatedTarget,
    tls_config: &Arc<ClientConfig>,
) -> SingleFetchOutcome {
    let Some(addr) = resolve_public_addr(&target.host, target.port).await else {
        return SingleFetchOutcome::Miss;
    };
    let Ok(tcp) = TcpStream::connect(addr).await else {
        return SingleFetchOutcome::Miss;
    };
    let Ok(request) = Request::builder()
        .method("GET")
        .uri(&target.path_and_query)
        .header(HOST, target.host.as_str())
        .header(
            ACCEPT,
            "image/x-icon, image/png, image/webp, image/gif, image/jpeg",
        )
        .header(USER_AGENT, "Beamshift")
        .header(CONNECTION, "close")
        .body(Empty::<Bytes>::new())
    else {
        return SingleFetchOutcome::Miss;
    };

    let response = match target.scheme {
        FetchScheme::Https => {
            let Ok(server_name) = ServerName::try_from(target.host.clone()) else {
                return SingleFetchOutcome::Miss;
            };
            let connector = TlsConnector::from(Arc::clone(tls_config));
            let Ok(tls_stream) = connector.connect(server_name, tcp).await else {
                return SingleFetchOutcome::Miss;
            };
            let Ok((mut sender, conn)) = http1::handshake(TokioIo::new(tls_stream)).await else {
                return SingleFetchOutcome::Miss;
            };
            let conn_task = tokio::spawn(conn);
            let res = sender.send_request(request).await;
            drop(sender);
            drop(conn_task);
            match res {
                Ok(resp) => resp,
                Err(_) => return SingleFetchOutcome::Miss,
            }
        }
        FetchScheme::Http => {
            let Ok((mut sender, conn)) = http1::handshake(TokioIo::new(tcp)).await else {
                return SingleFetchOutcome::Miss;
            };
            let conn_task = tokio::spawn(conn);
            let res = sender.send_request(request).await;
            drop(sender);
            drop(conn_task);
            match res {
                Ok(resp) => resp,
                Err(_) => return SingleFetchOutcome::Miss,
            }
        }
    };

    let status = response.status();
    if matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    ) {
        let next = response
            .headers()
            .get(LOCATION)
            .and_then(|val| val.to_str().ok())
            .and_then(|loc| parse_redirect_target(target, loc));
        return match next {
            Some(next_target) => SingleFetchOutcome::Redirect(next_target),
            None => SingleFetchOutcome::Miss,
        };
    }

    if !status.is_success() {
        return SingleFetchOutcome::Miss;
    }

    let mut body = response.into_body();
    let mut collected = BytesMut::new();
    while let Some(frame_res) = body.frame().await {
        let Ok(frame) = frame_res else {
            return SingleFetchOutcome::Miss;
        };
        if let Some(chunk) = frame.data_ref() {
            if collected.len().saturating_add(chunk.len()) > MAX_FAVICON_BYTES {
                return SingleFetchOutcome::Miss;
            }
            collected.extend_from_slice(chunk);
        }
    }
    SingleFetchOutcome::Ok(collected.freeze())
}

async fn fetch_favicon_from_origin(
    host: &str,
    tls_config: &Arc<ClientConfig>,
) -> Option<(Bytes, &'static str)> {
    let mut target = ValidatedTarget {
        scheme: FetchScheme::Https,
        host: host.to_owned(),
        port: FetchScheme::Https.default_port(),
        path_and_query: String::from("/favicon.ico"),
    };
    for _ in 0..=MAX_REDIRECTS {
        match fetch_single_target(&target, tls_config).await {
            SingleFetchOutcome::Ok(bytes) => {
                let content_type = sniff_favicon_content_type(&bytes)?;
                return Some((bytes, content_type));
            }
            SingleFetchOutcome::Redirect(next) => {
                target = next;
            }
            SingleFetchOutcome::Miss => return None,
        }
    }
    None
}

fn favicon_hit_response(bytes: Bytes, content_type: &'static str) -> Response {
    let mut response = Response::new(Body::from(bytes));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    drop(headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type)));
    drop(headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")));
    drop(headers.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    ));
    drop(headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=86400"),
    ));
    drop(headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer")));
    response
}

fn favicon_miss_response() -> Response {
    let mut response = StatusCode::NOT_FOUND.into_response();
    let headers = response.headers_mut();
    drop(headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=900"),
    ));
    drop(headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer")));
    response
}

fn favicon_entry_response(entry: CachedFaviconEntry) -> Response {
    match entry {
        CachedFaviconEntry::Found {
            bytes,
            content_type,
            ..
        } => favicon_hit_response(bytes, content_type),
        CachedFaviconEntry::Missing { .. } => favicon_miss_response(),
    }
}

pub async fn get_favicon(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Query(query): Query<FaviconQuery>,
) -> Response {
    drop(session);
    let Some(host) = query.host.as_deref().and_then(normalize_favicon_host) else {
        return StatusCode::BAD_REQUEST.into_response();
    };

    loop {
        if let Some(cached) = context.favicon_cache.get(&host) {
            return favicon_entry_response(cached);
        }

        match context.favicon_cache.acquire_in_flight(&host) {
            InFlightSlot::Follower(mut rx) => {
                if let Ok(guard) = rx.wait_for(Option::is_some).await
                    && let Some(entry) = guard.as_ref().cloned()
                {
                    return favicon_entry_response(entry);
                }
            }
            InFlightSlot::Leader(tx) => {
                let mut guard = InFlightGuard {
                    cache: &context.favicon_cache,
                    host: host.clone(),
                    active: true,
                };
                let entry = if let Some((bytes, content_type)) =
                    fetch_favicon_from_origin(&host, &context.favicon_cache.tls_config).await
                {
                    CachedFaviconEntry::Found {
                        bytes,
                        content_type,
                        cached_at: Instant::now(),
                    }
                } else {
                    debug!(host = %host, "favicon unavailable for host");
                    CachedFaviconEntry::Missing {
                        cached_at: Instant::now(),
                    }
                };
                context.favicon_cache.insert(host.clone(), entry.clone());
                {
                    let mut in_flight = lock_unpoison(&context.favicon_cache.in_flight);
                    drop(in_flight.remove(&host));
                }
                guard.active = false;
                drop(tx.send(Some(entry.clone())));
                return favicon_entry_response(entry);
            }
        }
    }
}
