// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeSet, HashMap};
use std::env;
use std::error::Error;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::{Duration, Instant};

use axum::body::{Body, to_bytes};
use axum::http::header::{CONNECTION, HOST};
use axum::http::{Method, Request, StatusCode};
use beamshift_contracts::{
    HostTlsStatusDto, TailscaleTlsIssueDto, TailscaleTlsIssueKindWire, TailscaleTlsServingModeWire,
};
use beamshift_core::change::{ChangeBus, ChangeScope, ChangeSignal, ChangeTopic};
use futures_util::future::join_all;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use rustls::ServerConfig;
use rustls::pki_types::pem::{self, PemObject};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use serde::Deserialize;
use time::OffsetDateTime;
use tokio::net::UnixStream;
use tokio::sync::watch;
use tokio::task::{AbortHandle, JoinHandle};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, warn};
use x509_parser::certificate::X509Certificate;
use x509_parser::error::X509Error;
use x509_parser::nom;
use x509_parser::prelude::FromDer;

use super::subject_names::{HostName, SubjectName};

// Default Linux socket path in tailscale/tailscale paths.DefaultTailscaledSocket (checked 2026-12-21).
const DEFAULT_TAILSCALE_SOCKET_PATH: &str = "/var/run/tailscale/tailscaled.sock";
const TAILSCALE_SOCKET_ENV_VAR: &str = "BEAMSHIFT_TAILSCALE_SOCKET";

// LocalAPI HTTP Host header expected by tailscale/tailscale client/local (checked 2026-12-21).
const LOCALAPI_HOST: &str = "local-tailscaled.sock";
// LocalAPI node status endpoint in tailscale/tailscale ipn/localapi (checked 2026-12-21).
const STATUS_PATH: &str = "/localapi/v0/status?peers=false";
// Tailscale HTTPS certificate domain suffix (checked 2026-12-21).
const TAILSCALE_DOMAIN_SUFFIX: &str = ".ts.net";
// ipn.Running.String() from tailscale/tailscale ipn/backend.go (checked 2026-12-21).
const BACKEND_STATE_RUNNING: &str = "Running";
// External limit: cap LocalAPI response buffering at 1 MiB to avoid unbounded allocation.
const MAX_LOCALAPI_RESPONSE_BYTES: usize = 1024 * 1024;
// External limit: bound local IPC status checks against tailscaled.
const TAILSCALE_STATUS_TIMEOUT: Duration = Duration::from_secs(5);
// External limit: first-time ACME issuance through tailscaled can take tens of seconds.
const TAILSCALE_CERT_TIMEOUT: Duration = Duration::from_secs(60);
// External limit: avoid polling a failing LocalAPI status socket on every handshake.
const STATUS_FAILURE_COOLDOWN: Duration = Duration::from_secs(5);
// External limit: avoid hammering ACME rate limits on repeated failed certificate issuance.
const CERT_FAILURE_COOLDOWN: Duration = Duration::from_secs(60);
// External limit: LocalAPI has no push subscription for CertDomains changes.
const CERT_DOMAINS_TTL: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailscaleSocketConfig {
    pub path: PathBuf,
    pub explicit: bool,
}

#[must_use]
pub fn resolve_tailscale_socket(cli_override: Option<&Path>) -> TailscaleSocketConfig {
    if let Some(path) = cli_override {
        return TailscaleSocketConfig {
            path: path.to_path_buf(),
            explicit: true,
        };
    }
    match env::var_os(TAILSCALE_SOCKET_ENV_VAR).filter(|value| !value.is_empty()) {
        Some(value) => TailscaleSocketConfig {
            path: PathBuf::from(value),
            explicit: true,
        },
        None => TailscaleSocketConfig {
            path: PathBuf::from(DEFAULT_TAILSCALE_SOCKET_PATH),
            explicit: false,
        },
    }
}

#[must_use]
pub(super) fn normalize_tailscale_domain(raw: &str) -> Option<String> {
    let host = HostName::parse(raw)?;
    let name = host.as_str();
    (name.len() > TAILSCALE_DOMAIN_SUFFIX.len() && name.ends_with(TAILSCALE_DOMAIN_SUFFIX))
        .then(|| name.to_owned())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TailscaleTlsIssue {
    SocketUnavailable {
        socket_path: PathBuf,
        serving: TailscaleTlsServingModeWire,
    },
    SocketPermissionDenied {
        socket_path: PathBuf,
        serving: TailscaleTlsServingModeWire,
    },
    DaemonNotRunning {
        serving: TailscaleTlsServingModeWire,
    },
    StatusUnavailable {
        serving: TailscaleTlsServingModeWire,
    },
    HttpsDisabled {
        serving: TailscaleTlsServingModeWire,
    },
    CertPermissionDenied {
        domain: String,
        serving: TailscaleTlsServingModeWire,
    },
    ProvisioningTimedOut {
        domain: String,
        serving: TailscaleTlsServingModeWire,
    },
    ProvisioningFailed {
        domain: String,
        serving: TailscaleTlsServingModeWire,
    },
}

impl TailscaleTlsIssue {
    #[must_use]
    pub(super) fn kind(&self) -> TailscaleTlsIssueKindWire {
        match self {
            Self::SocketUnavailable { .. } => TailscaleTlsIssueKindWire::SocketUnavailable,
            Self::SocketPermissionDenied { .. } => {
                TailscaleTlsIssueKindWire::SocketPermissionDenied
            }
            Self::DaemonNotRunning { .. } => TailscaleTlsIssueKindWire::DaemonNotRunning,
            Self::StatusUnavailable { .. } => TailscaleTlsIssueKindWire::StatusUnavailable,
            Self::HttpsDisabled { .. } => TailscaleTlsIssueKindWire::HttpsDisabled,
            Self::CertPermissionDenied { .. } => TailscaleTlsIssueKindWire::CertPermissionDenied,
            Self::ProvisioningTimedOut { .. } => TailscaleTlsIssueKindWire::ProvisioningTimedOut,
            Self::ProvisioningFailed { .. } => TailscaleTlsIssueKindWire::ProvisioningFailed,
        }
    }

    #[must_use]
    fn domain(&self) -> Option<&str> {
        match self {
            Self::CertPermissionDenied { domain, .. }
            | Self::ProvisioningTimedOut { domain, .. }
            | Self::ProvisioningFailed { domain, .. } => Some(domain.as_str()),
            Self::SocketUnavailable { .. }
            | Self::SocketPermissionDenied { .. }
            | Self::DaemonNotRunning { .. }
            | Self::StatusUnavailable { .. }
            | Self::HttpsDisabled { .. } => None,
        }
    }

    #[must_use]
    fn to_dto(&self) -> TailscaleTlsIssueDto {
        let (domain, socket_path, serving) = match self {
            Self::SocketUnavailable {
                socket_path,
                serving,
            }
            | Self::SocketPermissionDenied {
                socket_path,
                serving,
            } => (None, Some(socket_path.display().to_string()), *serving),
            Self::DaemonNotRunning { serving }
            | Self::StatusUnavailable { serving }
            | Self::HttpsDisabled { serving } => (None, None, *serving),
            Self::CertPermissionDenied { domain, serving }
            | Self::ProvisioningTimedOut { domain, serving }
            | Self::ProvisioningFailed { domain, serving } => {
                (Some(domain.clone()), None, *serving)
            }
        };
        TailscaleTlsIssueDto {
            kind: self.kind(),
            domain,
            socket_path,
            serving,
        }
    }
}

pub struct TailscaleTlsState {
    issue: StdMutex<Option<TailscaleTlsIssue>>,
    bus: Arc<dyn ChangeBus>,
}

impl TailscaleTlsState {
    #[must_use]
    pub fn new(bus: Arc<dyn ChangeBus>) -> Self {
        Self {
            issue: StdMutex::new(None),
            bus,
        }
    }

    #[must_use]
    pub fn snapshot(&self, tls_enabled: bool) -> HostTlsStatusDto {
        let issue = self
            .issue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(TailscaleTlsIssue::to_dto);
        HostTlsStatusDto {
            tls_enabled,
            tailscale_issue: issue,
        }
    }

    fn record_issue(&self, next: TailscaleTlsIssue) -> bool {
        let changed = {
            let mut guard = self.issue.lock().unwrap_or_else(PoisonError::into_inner);
            if guard.as_ref() == Some(&next) {
                false
            } else {
                *guard = Some(next);
                true
            }
        };
        if changed {
            self.bus.publish(ChangeSignal::scoped(
                ChangeTopic::HostTls,
                ChangeScope::HostNetwork,
            ));
        }
        changed
    }

    fn clear_issue_for_domain(&self, domain: &str) {
        let changed = {
            let mut guard = self.issue.lock().unwrap_or_else(PoisonError::into_inner);
            let should_clear = guard
                .as_ref()
                .is_some_and(|current| current.domain() == Some(domain));
            if should_clear {
                guard.take().is_some()
            } else {
                false
            }
        };
        if changed {
            self.bus.publish(ChangeSignal::scoped(
                ChangeTopic::HostTls,
                ChangeScope::HostNetwork,
            ));
        }
    }

    fn clear_node_issue(&self) {
        let changed = {
            let mut guard = self.issue.lock().unwrap_or_else(PoisonError::into_inner);
            let should_clear = guard
                .as_ref()
                .is_some_and(|current| current.domain().is_none());
            if should_clear {
                guard.take().is_some()
            } else {
                false
            }
        };
        if changed {
            self.bus.publish(ChangeSignal::scoped(
                ChangeTopic::HostTls,
                ChangeScope::HostNetwork,
            ));
        }
    }
}

#[derive(Debug)]
pub enum TailscaleLocalApiError {
    SocketPermissionDenied {
        socket_path: PathBuf,
        source: io::Error,
    },
    SocketConnect {
        socket_path: PathBuf,
        source: io::Error,
    },
    BuildRequest(axum::http::Error),
    Http(hyper::Error),
    ReadBody(axum::Error),
    UnexpectedStatus {
        status: StatusCode,
    },
    DecodeStatus(serde_json::Error),
}

impl fmt::Display for TailscaleLocalApiError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SocketPermissionDenied { socket_path, .. } => {
                write!(
                    formatter,
                    "permission denied opening {}",
                    socket_path.display()
                )
            }
            Self::SocketConnect {
                socket_path,
                source,
            } => write!(
                formatter,
                "failed to connect to {}: {source}",
                socket_path.display()
            ),
            Self::BuildRequest(err) => write!(formatter, "failed to build LocalAPI request: {err}"),
            Self::Http(err) => write!(formatter, "LocalAPI HTTP request failed: {err}"),
            Self::ReadBody(err) => write!(formatter, "failed to read LocalAPI response: {err}"),
            Self::UnexpectedStatus { status } => {
                write!(formatter, "LocalAPI returned HTTP {status}")
            }
            Self::DecodeStatus(err) => {
                write!(formatter, "failed to parse LocalAPI status JSON: {err}")
            }
        }
    }
}

impl Error for TailscaleLocalApiError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::SocketPermissionDenied { source, .. } | Self::SocketConnect { source, .. } => {
                Some(source)
            }
            Self::BuildRequest(source) => Some(source),
            Self::Http(source) => Some(source),
            Self::ReadBody(source) => Some(source),
            Self::DecodeStatus(source) => Some(source),
            Self::UnexpectedStatus { .. } => None,
        }
    }
}

#[derive(Debug, Deserialize)]
struct LocalApiStatusResponse {
    #[serde(rename = "BackendState", default)]
    backend_state: Option<String>,
    #[serde(rename = "CertDomains", default)]
    cert_domains: Vec<String>,
}

struct TailscaleNodeStatus {
    backend_state: Option<String>,
    cert_domains: BTreeSet<String>,
}

async fn query_tailscale_status(
    socket_path: &Path,
) -> Result<TailscaleNodeStatus, TailscaleLocalApiError> {
    let (status, body) = send_localapi_get(socket_path, STATUS_PATH).await?;
    if !status.is_success() {
        return Err(TailscaleLocalApiError::UnexpectedStatus { status });
    }
    let parsed: LocalApiStatusResponse =
        serde_json::from_slice(&body).map_err(TailscaleLocalApiError::DecodeStatus)?;
    let cert_domains = parsed
        .cert_domains
        .iter()
        .filter_map(|domain| HostName::parse(domain).map(|host| host.as_str().to_owned()))
        .collect();
    Ok(TailscaleNodeStatus {
        backend_state: parsed.backend_state,
        cert_domains,
    })
}

pub async fn query_tailscale_cert_domains(
    socket_path: &Path,
) -> Result<Vec<String>, TailscaleLocalApiError> {
    let status = query_tailscale_status(socket_path).await?;
    Ok(status.cert_domains.into_iter().collect())
}

struct AbortOnDrop {
    abort_handle: AbortHandle,
    active: bool,
}

impl AbortOnDrop {
    const fn new(abort_handle: AbortHandle) -> Self {
        Self {
            abort_handle,
            active: true,
        }
    }

    async fn finish<T>(mut self, handle: JoinHandle<T>) -> Result<T, tokio::task::JoinError> {
        let result = handle.await;
        self.active = false;
        result
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if self.active {
            self.abort_handle.abort();
        }
    }
}

async fn send_localapi_get(
    socket_path: &Path,
    path_and_query: &str,
) -> Result<(StatusCode, Vec<u8>), TailscaleLocalApiError> {
    let stream = UnixStream::connect(socket_path).await.map_err(|source| {
        if source.kind() == io::ErrorKind::PermissionDenied {
            TailscaleLocalApiError::SocketPermissionDenied {
                socket_path: socket_path.to_path_buf(),
                source,
            }
        } else {
            TailscaleLocalApiError::SocketConnect {
                socket_path: socket_path.to_path_buf(),
                source,
            }
        }
    })?;

    let (mut sender, conn) = http1::handshake(TokioIo::new(stream))
        .await
        .map_err(TailscaleLocalApiError::Http)?;
    let conn_task = tokio::spawn(conn);
    let conn_guard = AbortOnDrop::new(conn_task.abort_handle());

    let request = Request::builder()
        .method(Method::GET)
        .uri(path_and_query)
        .header(HOST, LOCALAPI_HOST)
        .header(CONNECTION, "close")
        .body(Body::empty())
        .map_err(TailscaleLocalApiError::BuildRequest)?;

    let response = sender
        .send_request(request)
        .await
        .map_err(TailscaleLocalApiError::Http)?;
    let status = response.status();
    let bytes = to_bytes(Body::new(response.into_body()), MAX_LOCALAPI_RESPONSE_BYTES)
        .await
        .map_err(TailscaleLocalApiError::ReadBody)?;
    drop(sender);

    match conn_guard.finish(conn_task).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            debug!(%err, "LocalAPI HTTP connection closed with error after response");
        }
        Err(err) => debug!(%err, "LocalAPI HTTP connection driver task ended abnormally"),
    }

    Ok((status, bytes.to_vec()))
}

#[derive(Clone)]
struct CachedDomainCert {
    config: Arc<ServerConfig>,
    not_before: OffsetDateTime,
    not_after: OffsetDateTime,
    last_refresh_attempt: Option<Instant>,
}

impl CachedDomainCert {
    fn is_expired(&self, now: OffsetDateTime) -> bool {
        now >= self.not_after
    }

    fn needs_proactive_renewal(&self, now: OffsetDateTime) -> bool {
        let remaining = self.not_after - now;
        let validity = self.not_after - self.not_before;
        let threshold = (validity / 3_i32).min(super::RENEWAL_MARGIN);
        remaining <= threshold
    }

    fn renewal_reattempt_due(&self, now: OffsetDateTime, instant_now: Instant) -> bool {
        let Some(last_attempt) = self.last_refresh_attempt else {
            return true;
        };
        let remaining = self.not_after - now;
        let spacing = Duration::try_from(remaining / 10_i32)
            .unwrap_or(Duration::ZERO)
            .max(CERT_FAILURE_COOLDOWN);
        instant_now.saturating_duration_since(last_attempt) >= spacing
    }
}

#[derive(Clone)]
struct FailedAttempt {
    issue: TailscaleTlsIssue,
    retry_after: Instant,
}

#[derive(Clone)]
enum CertDomainsCache {
    Loaded {
        domains: BTreeSet<String>,
        refreshed_at: Instant,
    },
    SocketAbsent {
        checked_at: Instant,
    },
    Failed {
        issue: TailscaleTlsIssue,
        failed_at: Instant,
    },
}

#[derive(Clone)]
enum InFlightState<T> {
    Pending,
    Finished(T),
}

#[derive(Clone)]
enum CertDomainsWatchResult {
    Authorized(BTreeSet<String>),
    SocketAbsent,
    Failed(TailscaleTlsIssue),
}

type FetchOutcome = Result<Arc<ServerConfig>, TailscaleTlsIssue>;

async fn wait_for_watch<T: Clone>(receiver: &mut watch::Receiver<InFlightState<T>>) -> Option<T> {
    loop {
        if let InFlightState::Finished(value) = receiver.borrow_and_update().clone() {
            return Some(value);
        }
        if receiver.changed().await.is_err() {
            return None;
        }
    }
}

#[derive(Default)]
struct ResolverInner {
    cert_domains: Option<CertDomainsCache>,
    cert_domains_in_flight: Option<watch::Receiver<InFlightState<CertDomainsWatchResult>>>,
    cache: HashMap<String, CachedDomainCert>,
    in_flight: HashMap<String, watch::Receiver<InFlightState<FetchOutcome>>>,
    recent_failures: HashMap<String, FailedAttempt>,
    background_refresh_running: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefreshTrigger {
    ServerStart,
    ClientRequest,
}

struct BackgroundRefreshGuard {
    inner: Arc<StdMutex<ResolverInner>>,
}

impl Drop for BackgroundRefreshGuard {
    fn drop(&mut self) {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .background_refresh_running = false;
    }
}

struct CertDomainsInFlightGuard {
    inner: Arc<StdMutex<ResolverInner>>,
    completed: bool,
}

impl Drop for CertDomainsInFlightGuard {
    fn drop(&mut self) {
        if !self.completed {
            let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if inner.cert_domains_in_flight.take().is_none() {
                debug!("in-flight Tailscale CertDomains entry was already cleared");
            }
        }
    }
}

struct InFlightGuard {
    inner: Arc<StdMutex<ResolverInner>>,
    domain: String,
    completed: bool,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if !self.completed {
            let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if inner.in_flight.remove(&self.domain).is_none() {
                debug!(
                    domain = %self.domain,
                    "in-flight Tailscale TLS entry was already cleared"
                );
            }
        }
    }
}

enum CachedLookup {
    ServeFresh(Arc<ServerConfig>),
    ServeExisting(Arc<ServerConfig>),
    ServeAndRenew {
        config: Arc<ServerConfig>,
        sender: watch::Sender<InFlightState<FetchOutcome>>,
        guard: InFlightGuard,
        attempt_started: Instant,
    },
    Miss,
}

enum CertDomainsDecision {
    Ready(BTreeSet<String>),
    SocketAbsent,
    CooldownFailure(TailscaleTlsIssue),
    JoinInFlight(watch::Receiver<InFlightState<CertDomainsWatchResult>>),
    StartFetch {
        sender: watch::Sender<InFlightState<CertDomainsWatchResult>>,
        guard: CertDomainsInFlightGuard,
    },
}

enum AuthorizedDomainDecision {
    ServeFresh(Arc<ServerConfig>),
    ServeExisting(Arc<ServerConfig>),
    ServeAndRenew {
        config: Arc<ServerConfig>,
        sender: watch::Sender<InFlightState<FetchOutcome>>,
        guard: InFlightGuard,
        attempt_started: Instant,
    },
    CooldownFailure(TailscaleTlsIssue),
    JoinInFlight(watch::Receiver<InFlightState<FetchOutcome>>),
    StartFetch {
        sender: watch::Sender<InFlightState<FetchOutcome>>,
        guard: InFlightGuard,
        attempt_started: Instant,
    },
}

enum CertDomainsFetchOutcome {
    Authorized(BTreeSet<String>),
    Silent,
    Failed {
        issue: TailscaleTlsIssue,
        issue_changed: bool,
    },
}

enum CertFetchResult {
    Cert(Arc<ServerConfig>),
    Failed {
        issue: TailscaleTlsIssue,
        issue_changed: bool,
    },
}

pub(super) enum ResolveOutcome {
    Cert(Arc<ServerConfig>),
    FallbackSilent,
    FallbackWithIssue {
        issue: TailscaleTlsIssue,
        issue_changed: bool,
    },
}

#[derive(Clone)]
pub struct TailscaleTlsResolver {
    socket_path: PathBuf,
    socket_explicit: bool,
    state: Arc<TailscaleTlsState>,
    shutdown: CancellationToken,
    refresh_tasks: TaskTracker,
    inner: Arc<StdMutex<ResolverInner>>,
}

impl TailscaleTlsResolver {
    #[must_use]
    pub fn new(
        socket: TailscaleSocketConfig,
        state: Arc<TailscaleTlsState>,
        shutdown: CancellationToken,
    ) -> Self {
        Self {
            socket_path: socket.path,
            socket_explicit: socket.explicit,
            state,
            shutdown,
            refresh_tasks: TaskTracker::new(),
            inner: Arc::new(StdMutex::new(ResolverInner::default())),
        }
    }

    pub(super) async fn resolve_for_domain(&self, domain: &str) -> ResolveOutcome {
        if let Some(config) = self.cached_server_config(domain) {
            return ResolveOutcome::Cert(config);
        }

        let authorized_domains = match self.ensure_authorized_domains().await {
            CertDomainsFetchOutcome::Authorized(domains) => domains,
            CertDomainsFetchOutcome::Failed {
                issue,
                issue_changed,
            } => {
                return ResolveOutcome::FallbackWithIssue {
                    issue,
                    issue_changed,
                };
            }
            CertDomainsFetchOutcome::Silent => return ResolveOutcome::FallbackSilent,
        };

        if !authorized_domains.contains(domain) {
            debug!(
                %domain,
                "requested Tailscale SNI is not in this node's CertDomains; falling back silently"
            );
            return ResolveOutcome::FallbackSilent;
        }

        match self.decide_for_authorized_domain(domain) {
            AuthorizedDomainDecision::ServeFresh(config) => {
                self.state.clear_issue_for_domain(domain);
                ResolveOutcome::Cert(config)
            }
            AuthorizedDomainDecision::ServeExisting(config) => ResolveOutcome::Cert(config),
            AuthorizedDomainDecision::ServeAndRenew {
                config,
                sender,
                guard,
                attempt_started,
            } => {
                self.spawn_proactive_renewal(domain.to_owned(), sender, guard, attempt_started);
                ResolveOutcome::Cert(config)
            }
            AuthorizedDomainDecision::CooldownFailure(issue) => ResolveOutcome::FallbackWithIssue {
                issue,
                issue_changed: false,
            },
            AuthorizedDomainDecision::JoinInFlight(mut rx) => match wait_for_watch(&mut rx).await {
                Some(Ok(config)) => ResolveOutcome::Cert(config),
                Some(Err(issue)) => ResolveOutcome::FallbackWithIssue {
                    issue,
                    issue_changed: false,
                },
                None => ResolveOutcome::FallbackSilent,
            },
            AuthorizedDomainDecision::StartFetch {
                sender,
                guard,
                attempt_started,
            } => match self
                .run_cert_fetch(domain.to_owned(), sender, guard, attempt_started)
                .await
            {
                CertFetchResult::Cert(config) => ResolveOutcome::Cert(config),
                CertFetchResult::Failed {
                    issue,
                    issue_changed,
                } => ResolveOutcome::FallbackWithIssue {
                    issue,
                    issue_changed,
                },
            },
        }
    }

    pub(super) fn cached_server_config(&self, domain: &str) -> Option<Arc<ServerConfig>> {
        match self.lookup_cached_domain(domain) {
            CachedLookup::ServeFresh(config) => {
                self.state.clear_issue_for_domain(domain);
                Some(config)
            }
            CachedLookup::ServeExisting(config) => Some(config),
            CachedLookup::ServeAndRenew {
                config,
                sender,
                guard,
                attempt_started,
            } => {
                self.spawn_proactive_renewal(domain.to_owned(), sender, guard, attempt_started);
                Some(config)
            }
            CachedLookup::Miss => None,
        }
    }

    pub(super) fn warm_certificates(&self) {
        self.refresh_in_background(RefreshTrigger::ServerStart);
    }

    pub(super) fn cached_or_refreshing_server_config(
        &self,
        domain: &str,
    ) -> Option<Arc<ServerConfig>> {
        let cached = self.cached_server_config(domain);
        if cached.is_none() {
            self.refresh_in_background(RefreshTrigger::ClientRequest);
        }
        cached
    }

    fn refresh_in_background(&self, trigger: RefreshTrigger) {
        {
            let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if inner.background_refresh_running {
                return;
            }
            inner.background_refresh_running = true;
        }
        let guard = BackgroundRefreshGuard {
            inner: Arc::clone(&self.inner),
        };
        let resolver = self.clone();
        let shutdown = self.shutdown.clone();
        let handle = self.refresh_tasks.spawn(async move {
            tokio::select! {
                () = shutdown.cancelled() => {}
                () = resolver.refresh_node_certificates(trigger) => {}
            }
            drop(guard);
        });
        debug!(task_id = %handle.id(), ?trigger, "started Tailscale TLS certificate refresh");
    }

    async fn refresh_node_certificates(&self, trigger: RefreshTrigger) {
        let domains = match trigger {
            RefreshTrigger::ServerStart => self.load_cert_domains_without_reporting().await,
            RefreshTrigger::ClientRequest => match self.ensure_authorized_domains().await {
                CertDomainsFetchOutcome::Authorized(domains) => Some(domains),
                CertDomainsFetchOutcome::Silent | CertDomainsFetchOutcome::Failed { .. } => None,
            },
        };
        let Some(domains) = domains else {
            return;
        };
        let outcomes = join_all(
            domains
                .iter()
                .map(|domain| async move { (domain, self.resolve_for_domain(domain).await) }),
        )
        .await;
        for (domain, outcome) in outcomes {
            if let ResolveOutcome::FallbackWithIssue { issue, .. } = outcome {
                debug!(%domain, kind = ?issue.kind(), "Tailscale TLS certificate is not available");
            }
        }
    }

    async fn load_cert_domains_without_reporting(&self) -> Option<BTreeSet<String>> {
        let status = match tokio::time::timeout(
            TAILSCALE_STATUS_TIMEOUT,
            query_tailscale_status(&self.socket_path),
        )
        .await
        {
            Ok(Ok(status)) => status,
            Ok(Err(err)) => {
                debug!(%err, "skipping Tailscale TLS certificate warmup");
                return None;
            }
            Err(elapsed) => {
                debug!(%elapsed, "skipping Tailscale TLS certificate warmup");
                return None;
            }
        };
        let CertDomainsWatchResult::Authorized(domains) = classify_node_status(status) else {
            debug!("Tailscale offers no TLS certificates to warm up");
            return None;
        };
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.cert_domains = Some(CertDomainsCache::Loaded {
            domains: domains.clone(),
            refreshed_at: Instant::now(),
        });
        Some(domains)
    }

    pub async fn shutdown(&self) {
        if !self.refresh_tasks.close() {
            debug!("Tailscale TLS refresh task tracker was already closed");
        }
        self.refresh_tasks.wait().await;
    }

    fn lookup_cached_domain(&self, domain: &str) -> CachedLookup {
        let now = OffsetDateTime::now_utc();
        let instant_now = Instant::now();
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        self.lookup_cached_locked(&mut inner, domain, now, instant_now)
    }

    fn lookup_cached_locked(
        &self,
        inner: &mut ResolverInner,
        domain: &str,
        now: OffsetDateTime,
        instant_now: Instant,
    ) -> CachedLookup {
        let Some(cached) = inner.cache.get(domain).cloned() else {
            return CachedLookup::Miss;
        };
        if cached.is_expired(now) {
            return CachedLookup::Miss;
        }
        if !cached.needs_proactive_renewal(now) {
            return CachedLookup::ServeFresh(cached.config);
        }
        let in_cooldown = inner
            .recent_failures
            .get(domain)
            .is_some_and(|attempt| instant_now < attempt.retry_after);
        if inner.in_flight.contains_key(domain)
            || in_cooldown
            || !cached.renewal_reattempt_due(now, instant_now)
        {
            return CachedLookup::ServeExisting(cached.config);
        }
        if let Some(entry) = inner.cache.get_mut(domain) {
            entry.last_refresh_attempt = Some(instant_now);
        }
        let (sender, receiver) = watch::channel(InFlightState::Pending);
        if inner
            .in_flight
            .insert(domain.to_owned(), receiver)
            .is_some()
        {
            debug!(%domain, "replaced existing in-flight Tailscale TLS fetch");
        }
        let guard = InFlightGuard {
            inner: Arc::clone(&self.inner),
            domain: domain.to_owned(),
            completed: false,
        };
        CachedLookup::ServeAndRenew {
            config: cached.config,
            sender,
            guard,
            attempt_started: instant_now,
        }
    }

    async fn ensure_authorized_domains(&self) -> CertDomainsFetchOutcome {
        let decision = {
            let instant_now = Instant::now();
            let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            match &inner.cert_domains {
                Some(CertDomainsCache::Loaded {
                    domains,
                    refreshed_at,
                }) if instant_now.saturating_duration_since(*refreshed_at) < CERT_DOMAINS_TTL => {
                    CertDomainsDecision::Ready(domains.clone())
                }
                Some(CertDomainsCache::SocketAbsent { checked_at })
                    if instant_now.saturating_duration_since(*checked_at)
                        < STATUS_FAILURE_COOLDOWN =>
                {
                    CertDomainsDecision::SocketAbsent
                }
                Some(CertDomainsCache::Failed { issue, failed_at })
                    if instant_now.saturating_duration_since(*failed_at)
                        < STATUS_FAILURE_COOLDOWN =>
                {
                    CertDomainsDecision::CooldownFailure(issue.clone())
                }
                _ => {
                    if let Some(rx) = inner.cert_domains_in_flight.clone() {
                        CertDomainsDecision::JoinInFlight(rx)
                    } else {
                        let (sender, receiver) = watch::channel(InFlightState::Pending);
                        inner.cert_domains_in_flight = Some(receiver);
                        let guard = CertDomainsInFlightGuard {
                            inner: Arc::clone(&self.inner),
                            completed: false,
                        };
                        CertDomainsDecision::StartFetch { sender, guard }
                    }
                }
            }
        };

        match decision {
            CertDomainsDecision::Ready(domains) => CertDomainsFetchOutcome::Authorized(domains),
            CertDomainsDecision::SocketAbsent => CertDomainsFetchOutcome::Silent,
            CertDomainsDecision::CooldownFailure(issue) => CertDomainsFetchOutcome::Failed {
                issue,
                issue_changed: false,
            },
            CertDomainsDecision::JoinInFlight(mut rx) => match wait_for_watch(&mut rx).await {
                Some(CertDomainsWatchResult::Authorized(domains)) => {
                    CertDomainsFetchOutcome::Authorized(domains)
                }
                Some(CertDomainsWatchResult::Failed(issue)) => CertDomainsFetchOutcome::Failed {
                    issue,
                    issue_changed: false,
                },
                Some(CertDomainsWatchResult::SocketAbsent) | None => {
                    CertDomainsFetchOutcome::Silent
                }
            },
            CertDomainsDecision::StartFetch { sender, guard } => {
                self.run_cert_domains_fetch(sender, guard).await
            }
        }
    }

    async fn run_cert_domains_fetch(
        &self,
        sender: watch::Sender<InFlightState<CertDomainsWatchResult>>,
        mut guard: CertDomainsInFlightGuard,
    ) -> CertDomainsFetchOutcome {
        let fetched = tokio::time::timeout(
            TAILSCALE_STATUS_TIMEOUT,
            query_tailscale_status(&self.socket_path),
        )
        .await;

        let watch_result = match fetched {
            Ok(Ok(status)) => classify_node_status(status),
            Ok(Err(TailscaleLocalApiError::SocketConnect { source, .. }))
                if !self.socket_explicit && source.kind() == io::ErrorKind::NotFound =>
            {
                debug!(
                    socket = %self.socket_path.display(),
                    "default Tailscale socket is absent; falling back silently"
                );
                CertDomainsWatchResult::SocketAbsent
            }
            Ok(Err(err)) => {
                debug!(
                    %err,
                    socket = %self.socket_path.display(),
                    "failed to query Tailscale status"
                );
                CertDomainsWatchResult::Failed(map_node_localapi_error(
                    &self.socket_path,
                    &err,
                    TailscaleTlsServingModeWire::FallbackSelfSigned,
                ))
            }
            Err(_) => {
                debug!(
                    socket = %self.socket_path.display(),
                    "timed out querying Tailscale status"
                );
                CertDomainsWatchResult::Failed(TailscaleTlsIssue::StatusUnavailable {
                    serving: TailscaleTlsServingModeWire::FallbackSelfSigned,
                })
            }
        };

        let completed_at = Instant::now();
        {
            let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if inner.cert_domains_in_flight.take().is_none() {
                debug!("in-flight Tailscale CertDomains entry was already cleared");
            }
            guard.completed = true;
            inner.cert_domains = Some(match &watch_result {
                CertDomainsWatchResult::Authorized(domains) => CertDomainsCache::Loaded {
                    domains: domains.clone(),
                    refreshed_at: completed_at,
                },
                CertDomainsWatchResult::SocketAbsent => CertDomainsCache::SocketAbsent {
                    checked_at: completed_at,
                },
                CertDomainsWatchResult::Failed(issue) => CertDomainsCache::Failed {
                    issue: issue.clone(),
                    failed_at: completed_at,
                },
            });
        }

        let outcome = match watch_result.clone() {
            CertDomainsWatchResult::Authorized(domains) => {
                self.state.clear_node_issue();
                CertDomainsFetchOutcome::Authorized(domains)
            }
            CertDomainsWatchResult::SocketAbsent => CertDomainsFetchOutcome::Silent,
            CertDomainsWatchResult::Failed(issue) => {
                let issue_changed = self.state.record_issue(issue.clone());
                if issue_changed {
                    warn!(
                        socket = %self.socket_path.display(),
                        kind = ?issue.kind(),
                        "Tailscale LocalAPI status check failed"
                    );
                }
                CertDomainsFetchOutcome::Failed {
                    issue,
                    issue_changed,
                }
            }
        };
        if sender.send(InFlightState::Finished(watch_result)).is_err() {
            debug!("no concurrent waiters remained for Tailscale CertDomains fetch");
        }
        outcome
    }

    fn decide_for_authorized_domain(&self, domain: &str) -> AuthorizedDomainDecision {
        let now = OffsetDateTime::now_utc();
        let instant_now = Instant::now();
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);

        match self.lookup_cached_locked(&mut inner, domain, now, instant_now) {
            CachedLookup::ServeFresh(config) => {
                return AuthorizedDomainDecision::ServeFresh(config);
            }
            CachedLookup::ServeExisting(config) => {
                return AuthorizedDomainDecision::ServeExisting(config);
            }
            CachedLookup::ServeAndRenew {
                config,
                sender,
                guard,
                attempt_started,
            } => {
                return AuthorizedDomainDecision::ServeAndRenew {
                    config,
                    sender,
                    guard,
                    attempt_started,
                };
            }
            CachedLookup::Miss => {}
        }

        if let Some(attempt) = inner.recent_failures.get(domain)
            && instant_now < attempt.retry_after
        {
            return AuthorizedDomainDecision::CooldownFailure(attempt.issue.clone());
        }

        if let Some(receiver) = inner.in_flight.get(domain) {
            return AuthorizedDomainDecision::JoinInFlight(receiver.clone());
        }

        let (sender, receiver) = watch::channel(InFlightState::Pending);
        if inner
            .in_flight
            .insert(domain.to_owned(), receiver)
            .is_some()
        {
            debug!(%domain, "replaced existing in-flight Tailscale TLS fetch");
        }
        let guard = InFlightGuard {
            inner: Arc::clone(&self.inner),
            domain: domain.to_owned(),
            completed: false,
        };
        AuthorizedDomainDecision::StartFetch {
            sender,
            guard,
            attempt_started: instant_now,
        }
    }

    fn spawn_proactive_renewal(
        &self,
        domain: String,
        sender: watch::Sender<InFlightState<FetchOutcome>>,
        guard: InFlightGuard,
        attempt_started: Instant,
    ) {
        let resolver = self.clone();
        let shutdown = self.shutdown.clone();
        let handle = self.refresh_tasks.spawn(async move {
            tokio::select! {
                () = shutdown.cancelled() => {}
                outcome = resolver.run_cert_fetch(domain.clone(), sender, guard, attempt_started) => {
                    if let CertFetchResult::Failed { issue, issue_changed } = outcome {
                        if issue_changed {
                            warn!(
                                %domain,
                                kind = ?issue.kind(),
                                "proactive Tailscale TLS renewal failed; continuing with existing valid certificate"
                            );
                        } else {
                            debug!(
                                %domain,
                                kind = ?issue.kind(),
                                "proactive Tailscale TLS renewal failed; continuing with existing valid certificate"
                            );
                        }
                    }
                }
            }
        });
        debug!(task_id = %handle.id(), "scheduled proactive Tailscale TLS renewal");
    }

    async fn run_cert_fetch(
        &self,
        domain: String,
        sender: watch::Sender<InFlightState<FetchOutcome>>,
        mut guard: InFlightGuard,
        attempt_started: Instant,
    ) -> CertFetchResult {
        let fetched = tokio::time::timeout(
            TAILSCALE_CERT_TIMEOUT,
            fetch_domain_cert(&self.socket_path, &domain),
        )
        .await;

        let now = OffsetDateTime::now_utc();
        let watch_outcome = {
            let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if inner.in_flight.remove(&domain).is_none() {
                debug!(%domain, "in-flight Tailscale TLS entry was already cleared");
            }
            guard.completed = true;
            match fetched {
                Ok(Ok(mut cert)) => {
                    let config = Arc::clone(&cert.config);
                    if let Some(previous) = inner.cache.get(&domain)
                        && cert.not_after <= previous.not_after
                    {
                        cert.last_refresh_attempt = Some(attempt_started);
                    }
                    if inner.cache.insert(domain.clone(), cert).is_some() {
                        debug!(%domain, "updated cached Tailscale TLS certificate");
                    }
                    if inner.recent_failures.remove(&domain).is_some() {
                        debug!(%domain, "cleared prior Tailscale TLS failure cooldown");
                    }
                    Ok(config)
                }
                Ok(Err(err)) => {
                    debug!(%domain, %err, "Tailscale TLS certificate fetch failed");
                    let serving = serving_mode_for_cached_domain(&inner, &domain, now);
                    let issue = map_cert_fetch_error(&domain, &self.socket_path, &err, serving);
                    let attempt = FailedAttempt {
                        issue: issue.clone(),
                        retry_after: Instant::now() + CERT_FAILURE_COOLDOWN,
                    };
                    if inner
                        .recent_failures
                        .insert(domain.clone(), attempt)
                        .is_some()
                    {
                        debug!(%domain, "updated Tailscale TLS failure cooldown");
                    }
                    Err(issue)
                }
                Err(_) => {
                    debug!(%domain, "Tailscale TLS certificate fetch timed out");
                    let serving = serving_mode_for_cached_domain(&inner, &domain, now);
                    let issue = TailscaleTlsIssue::ProvisioningTimedOut {
                        domain: domain.clone(),
                        serving,
                    };
                    let attempt = FailedAttempt {
                        issue: issue.clone(),
                        retry_after: Instant::now() + CERT_FAILURE_COOLDOWN,
                    };
                    if inner
                        .recent_failures
                        .insert(domain.clone(), attempt)
                        .is_some()
                    {
                        debug!(%domain, "updated Tailscale TLS failure cooldown");
                    }
                    Err(issue)
                }
            }
        };

        let result = match watch_outcome.clone() {
            Ok(config) => {
                self.state.clear_issue_for_domain(&domain);
                CertFetchResult::Cert(config)
            }
            Err(issue) => {
                let issue_changed = self.state.record_issue(issue.clone());
                if issue_changed {
                    warn!(
                        %domain,
                        kind = ?issue.kind(),
                        "Tailscale TLS certificate provisioning failed"
                    );
                }
                CertFetchResult::Failed {
                    issue,
                    issue_changed,
                }
            }
        };
        if sender.send(InFlightState::Finished(watch_outcome)).is_err() {
            debug!(%domain, "no concurrent waiters remained for Tailscale TLS fetch");
        }
        result
    }
}

fn classify_node_status(status: TailscaleNodeStatus) -> CertDomainsWatchResult {
    match status.backend_state.as_deref() {
        Some(BACKEND_STATE_RUNNING) if !status.cert_domains.is_empty() => {
            CertDomainsWatchResult::Authorized(status.cert_domains)
        }
        Some(BACKEND_STATE_RUNNING) => {
            CertDomainsWatchResult::Failed(TailscaleTlsIssue::HttpsDisabled {
                serving: TailscaleTlsServingModeWire::FallbackSelfSigned,
            })
        }
        Some(_) => CertDomainsWatchResult::Failed(TailscaleTlsIssue::DaemonNotRunning {
            serving: TailscaleTlsServingModeWire::FallbackSelfSigned,
        }),
        None => CertDomainsWatchResult::Failed(TailscaleTlsIssue::StatusUnavailable {
            serving: TailscaleTlsServingModeWire::FallbackSelfSigned,
        }),
    }
}

fn serving_mode_for_cached_domain(
    inner: &ResolverInner,
    domain: &str,
    now: OffsetDateTime,
) -> TailscaleTlsServingModeWire {
    if inner
        .cache
        .get(domain)
        .is_some_and(|cached| !cached.is_expired(now))
    {
        TailscaleTlsServingModeWire::ExistingCertificate
    } else {
        TailscaleTlsServingModeWire::FallbackSelfSigned
    }
}

#[derive(Debug)]
enum CertFetchError {
    LocalApi(TailscaleLocalApiError),
    CertPermissionDenied,
    HttpStatus(StatusCode),
    ParseCert(CertPairParseError),
}

impl fmt::Display for CertFetchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LocalApi(err) => write!(formatter, "{err}"),
            Self::CertPermissionDenied => {
                formatter.write_str("tailscaled denied permission to fetch certificate")
            }
            Self::HttpStatus(status) => write!(formatter, "tailscaled returned HTTP {status}"),
            Self::ParseCert(err) => write!(formatter, "{err}"),
        }
    }
}

impl Error for CertFetchError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::LocalApi(source) => Some(source),
            Self::ParseCert(source) => Some(source),
            Self::CertPermissionDenied | Self::HttpStatus(_) => None,
        }
    }
}

async fn fetch_domain_cert(
    socket_path: &Path,
    domain: &str,
) -> Result<CachedDomainCert, CertFetchError> {
    let cert_path = format!("/localapi/v0/cert/{domain}?type=pair");
    let (status, body) = send_localapi_get(socket_path, &cert_path)
        .await
        .map_err(CertFetchError::LocalApi)?;

    if status == StatusCode::FORBIDDEN || status == StatusCode::UNAUTHORIZED {
        return Err(CertFetchError::CertPermissionDenied);
    }
    if !status.is_success() {
        return Err(CertFetchError::HttpStatus(status));
    }

    parse_cert_pair_bundle(&body, domain).map_err(CertFetchError::ParseCert)
}

fn map_node_localapi_error(
    socket_path: &Path,
    err: &TailscaleLocalApiError,
    serving: TailscaleTlsServingModeWire,
) -> TailscaleTlsIssue {
    match err {
        TailscaleLocalApiError::SocketPermissionDenied { socket_path, .. } => {
            TailscaleTlsIssue::SocketPermissionDenied {
                socket_path: socket_path.clone(),
                serving,
            }
        }
        TailscaleLocalApiError::SocketConnect { socket_path, .. } => {
            TailscaleTlsIssue::SocketUnavailable {
                socket_path: socket_path.clone(),
                serving,
            }
        }
        TailscaleLocalApiError::UnexpectedStatus { status }
            if *status == StatusCode::FORBIDDEN || *status == StatusCode::UNAUTHORIZED =>
        {
            TailscaleTlsIssue::SocketPermissionDenied {
                socket_path: socket_path.to_path_buf(),
                serving,
            }
        }
        TailscaleLocalApiError::BuildRequest(_)
        | TailscaleLocalApiError::Http(_)
        | TailscaleLocalApiError::ReadBody(_)
        | TailscaleLocalApiError::UnexpectedStatus { .. }
        | TailscaleLocalApiError::DecodeStatus(_) => {
            TailscaleTlsIssue::StatusUnavailable { serving }
        }
    }
}

fn map_cert_fetch_error(
    domain: &str,
    socket_path: &Path,
    err: &CertFetchError,
    serving: TailscaleTlsServingModeWire,
) -> TailscaleTlsIssue {
    match err {
        CertFetchError::LocalApi(local_err) => match local_err {
            TailscaleLocalApiError::SocketPermissionDenied { socket_path, .. } => {
                TailscaleTlsIssue::SocketPermissionDenied {
                    socket_path: socket_path.clone(),
                    serving,
                }
            }
            TailscaleLocalApiError::SocketConnect { socket_path, .. } => {
                TailscaleTlsIssue::SocketUnavailable {
                    socket_path: socket_path.clone(),
                    serving,
                }
            }
            TailscaleLocalApiError::UnexpectedStatus { status }
                if *status == StatusCode::FORBIDDEN || *status == StatusCode::UNAUTHORIZED =>
            {
                TailscaleTlsIssue::SocketPermissionDenied {
                    socket_path: socket_path.to_path_buf(),
                    serving,
                }
            }
            TailscaleLocalApiError::BuildRequest(_)
            | TailscaleLocalApiError::Http(_)
            | TailscaleLocalApiError::ReadBody(_)
            | TailscaleLocalApiError::UnexpectedStatus { .. }
            | TailscaleLocalApiError::DecodeStatus(_) => TailscaleTlsIssue::ProvisioningFailed {
                domain: domain.to_owned(),
                serving,
            },
        },
        CertFetchError::CertPermissionDenied => TailscaleTlsIssue::CertPermissionDenied {
            domain: domain.to_owned(),
            serving,
        },
        CertFetchError::HttpStatus(_) | CertFetchError::ParseCert(_) => {
            TailscaleTlsIssue::ProvisioningFailed {
                domain: domain.to_owned(),
                serving,
            }
        }
    }
}

#[derive(Debug)]
enum CertPairParseError {
    MalformedCertificatePem(pem::Error),
    MissingCertificates,
    MalformedPrivateKeyPem(pem::Error),
    MalformedLeafCertificate(nom::Err<X509Error>),
    TrailingLeafData,
    MalformedSubjectNames(X509Error),
    DomainMismatch { expected_domain: String },
    InvalidValidityWindow,
    NotYetValid,
    AlreadyExpired,
    RejectedByTls(rustls::Error),
}

impl fmt::Display for CertPairParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MalformedCertificatePem(err) => {
                write!(formatter, "invalid certificate PEM bundle: {err}")
            }
            Self::MissingCertificates => {
                formatter.write_str("certificate bundle contained no certificates")
            }
            Self::MalformedPrivateKeyPem(err) => {
                write!(formatter, "invalid private key PEM: {err}")
            }
            Self::MalformedLeafCertificate(err) => {
                write!(
                    formatter,
                    "leaf certificate could not be parsed as X.509: {err}"
                )
            }
            Self::TrailingLeafData => {
                formatter.write_str("leaf certificate contained trailing DER bytes")
            }
            Self::MalformedSubjectNames(err) => {
                write!(
                    formatter,
                    "leaf certificate subject alternative names are malformed: {err}"
                )
            }
            Self::DomainMismatch { expected_domain } => {
                write!(
                    formatter,
                    "leaf certificate SANs do not cover {expected_domain}"
                )
            }
            Self::InvalidValidityWindow => {
                formatter.write_str("leaf certificate had an invalid validity window")
            }
            Self::NotYetValid => formatter.write_str("leaf certificate is not yet valid"),
            Self::AlreadyExpired => formatter.write_str("leaf certificate is already expired"),
            Self::RejectedByTls(err) => {
                write!(formatter, "TLS rejected certificate and key: {err}")
            }
        }
    }
}

impl Error for CertPairParseError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::MalformedCertificatePem(source) | Self::MalformedPrivateKeyPem(source) => {
                Some(source)
            }
            Self::MalformedLeafCertificate(source) => Some(source),
            Self::MalformedSubjectNames(source) => Some(source),
            Self::RejectedByTls(source) => Some(source),
            Self::MissingCertificates
            | Self::TrailingLeafData
            | Self::DomainMismatch { .. }
            | Self::InvalidValidityWindow
            | Self::NotYetValid
            | Self::AlreadyExpired => None,
        }
    }
}

fn parse_cert_pair_bundle(
    pem_bundle: &[u8],
    expected_domain: &str,
) -> Result<CachedDomainCert, CertPairParseError> {
    let certificates: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(pem_bundle)
        .collect::<Result<Vec<_>, _>>()
        .map_err(CertPairParseError::MalformedCertificatePem)?;
    let Some(leaf) = certificates.first() else {
        return Err(CertPairParseError::MissingCertificates);
    };
    let private_key = PrivateKeyDer::from_pem_slice(pem_bundle)
        .map_err(CertPairParseError::MalformedPrivateKeyPem)?;

    let (trailing, parsed_leaf) =
        X509Certificate::from_der(leaf).map_err(CertPairParseError::MalformedLeafCertificate)?;
    if !trailing.is_empty() {
        return Err(CertPairParseError::TrailingLeafData);
    }
    let Some(expected_host) = HostName::parse(expected_domain) else {
        return Err(CertPairParseError::DomainMismatch {
            expected_domain: expected_domain.to_owned(),
        });
    };
    let certified = super::certified_subject_names(&parsed_leaf)
        .map_err(CertPairParseError::MalformedSubjectNames)?;
    if !certified.contains(&SubjectName::Dns(expected_host)) {
        return Err(CertPairParseError::DomainMismatch {
            expected_domain: expected_domain.to_owned(),
        });
    }

    let not_before = parsed_leaf.validity().not_before.to_datetime();
    let not_after = parsed_leaf.validity().not_after.to_datetime();
    if not_after <= not_before {
        return Err(CertPairParseError::InvalidValidityWindow);
    }
    let now = OffsetDateTime::now_utc();
    if now < not_before {
        return Err(CertPairParseError::NotYetValid);
    }
    if now >= not_after {
        return Err(CertPairParseError::AlreadyExpired);
    }

    let config = super::build_server_config_with_chain(certificates, private_key)
        .map_err(CertPairParseError::RejectedByTls)?;
    Ok(CachedDomainCert {
        config: Arc::new(config),
        not_before,
        not_after,
        last_refresh_attempt: None,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use axum::Router;
    use axum::extract::{Path as AxumPath, Query, State};
    use axum::routing::get;
    use beamshift_core::change::{ChangeBus, ChangeScope, ChangeSignal, ChangeTopic};
    use hyper::server::conn::http1 as hyper_http1;
    use hyper_util::service::TowerToHyperService;
    use rcgen::{
        BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose,
        IsCa, Issuer, KeyPair, KeyUsagePurpose, PKCS_ECDSA_P256_SHA256,
    };
    use rustls::ClientConfig;
    use rustls::RootCertStore;
    use rustls::pki_types::ServerName;
    use time::Duration as TimeDuration;
    use tokio::net::{TcpListener, TcpStream, UnixListener};
    use tokio::sync::{Mutex as TokioMutex, Notify, oneshot};
    use tokio_rustls::TlsConnector;
    use uuid::Uuid;

    use super::*;

    #[derive(Default)]
    struct RecordingBus {
        signals: StdMutex<Vec<ChangeSignal>>,
    }

    impl RecordingBus {
        fn take_signals(&self) -> Vec<ChangeSignal> {
            let mut guard = self.signals.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut *guard)
        }
    }

    impl ChangeBus for RecordingBus {
        fn publish(&self, signal: ChangeSignal) {
            self.signals
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(signal);
        }
    }

    struct TempSocketDir {
        dir: PathBuf,
    }

    impl TempSocketDir {
        fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
            let dir = env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
            fs::create_dir_all(&dir)?;
            Ok(Self { dir })
        }

        fn socket_path(&self) -> PathBuf {
            self.dir.join("tailscaled.sock")
        }
    }

    impl Drop for TempSocketDir {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.dir)
                && err.kind() != io::ErrorKind::NotFound
            {
                eprintln!("cleanup failed for {}: {err}", self.dir.display());
            }
        }
    }

    struct CertChainFixture {
        ca_der: CertificateDer<'static>,
        bundle_pem: String,
    }

    fn make_cert_chain(
        domain: &str,
        not_before: OffsetDateTime,
        not_after: OffsetDateTime,
    ) -> Result<CertChainFixture, Box<dyn Error>> {
        let ca_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
        let mut ca_params = CertificateParams::default();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let mut ca_dn = DistinguishedName::new();
        ca_dn.push(DnType::CommonName, "Test Tailscale Intermediate CA");
        ca_params.distinguished_name = ca_dn;
        ca_params.not_before = OffsetDateTime::now_utc() - TimeDuration::days(30);
        ca_params.not_after = OffsetDateTime::now_utc() + TimeDuration::days(365);
        let ca_cert = ca_params.self_signed(&ca_key)?;
        let issuer = Issuer::from_params(&ca_params, &ca_key);

        let leaf_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
        let mut leaf_params = CertificateParams::new(vec![domain.to_owned()])?;
        leaf_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        leaf_params.not_before = not_before;
        leaf_params.not_after = not_after;
        let leaf_cert = leaf_params.signed_by(&leaf_key, &issuer)?;

        let bundle_pem = format!(
            "{}\n{}\n{}",
            leaf_cert.pem(),
            ca_cert.pem(),
            leaf_key.serialize_pem()
        );
        Ok(CertChainFixture {
            ca_der: ca_cert.der().clone(),
            bundle_pem,
        })
    }

    struct CertGate {
        entered_tx: oneshot::Sender<()>,
        release_rx: oneshot::Receiver<()>,
    }

    #[derive(Clone)]
    struct MockLocalApiState {
        status_override: Arc<TokioMutex<Option<(StatusCode, String)>>>,
        backend_state: Arc<TokioMutex<Option<String>>>,
        cert_domains: Arc<TokioMutex<Vec<String>>>,
        cert_responses: Arc<TokioMutex<Vec<(StatusCode, String)>>>,
        cert_requests: Arc<StdMutex<usize>>,
        status_requests: Arc<StdMutex<usize>>,
        cert_gate: Arc<TokioMutex<Option<CertGate>>>,
        cert_fetched_notify: Arc<Notify>,
    }

    impl MockLocalApiState {
        fn new(domains: Vec<&str>) -> Self {
            Self {
                status_override: Arc::new(TokioMutex::new(None)),
                backend_state: Arc::new(TokioMutex::new(Some(String::from(BACKEND_STATE_RUNNING)))),
                cert_domains: Arc::new(TokioMutex::new(
                    domains.into_iter().map(str::to_owned).collect(),
                )),
                cert_responses: Arc::new(TokioMutex::new(Vec::new())),
                cert_requests: Arc::new(StdMutex::new(0)),
                status_requests: Arc::new(StdMutex::new(0)),
                cert_gate: Arc::new(TokioMutex::new(None)),
                cert_fetched_notify: Arc::new(Notify::new()),
            }
        }

        fn cert_request_count(&self) -> usize {
            *self
                .cert_requests
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
        }

        fn status_request_count(&self) -> usize {
            *self
                .status_requests
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
        }
    }

    struct MockLocalApiServer {
        dir: TempSocketDir,
        socket_path: PathBuf,
        state: MockLocalApiState,
        shutdown: CancellationToken,
        task: JoinHandle<()>,
    }

    impl MockLocalApiServer {
        fn start(domains: Vec<&str>) -> Result<Self, Box<dyn Error>> {
            let dir = TempSocketDir::new("beamshift-ts-mock")?;
            let socket_path = dir.socket_path();
            Self::start_at(dir, socket_path, domains)
        }

        fn start_at(
            dir: TempSocketDir,
            socket_path: PathBuf,
            domains: Vec<&str>,
        ) -> Result<Self, Box<dyn Error>> {
            let listener = UnixListener::bind(&socket_path)?;
            let state = MockLocalApiState::new(domains);
            let shutdown = CancellationToken::new();

            let router = Router::new()
                .route("/localapi/v0/status", get(mock_status))
                .route("/localapi/v0/cert/{domain}", get(mock_cert))
                .with_state(state.clone());

            let server_shutdown = shutdown.clone();
            let task = tokio::spawn(async move {
                let mut connections = futures_util::stream::FuturesUnordered::new();
                loop {
                    tokio::select! {
                        () = server_shutdown.cancelled() => break,
                        Some(done) = futures_util::StreamExt::next(&mut connections) => {
                            if let Err(err) = done {
                                eprintln!("mock LocalAPI connection task failed: {err}");
                            }
                        }
                        accepted = listener.accept() => {
                            let Ok((stream, _)) = accepted else {
                                break;
                            };
                            let app = router.clone();
                            connections.push(tokio::spawn(async move {
                                if let Err(err) = hyper_http1::Builder::new()
                                    .serve_connection(
                                        TokioIo::new(stream),
                                        TowerToHyperService::new(app),
                                    )
                                    .await
                                {
                                    debug!(%err, "mock LocalAPI connection ended");
                                }
                            }));
                        }
                    }
                }
                while let Some(done) = futures_util::StreamExt::next(&mut connections).await {
                    if let Err(err) = done {
                        eprintln!("mock LocalAPI connection task failed during shutdown: {err}");
                    }
                }
            });

            Ok(Self {
                dir,
                socket_path,
                state,
                shutdown,
                task,
            })
        }

        async fn stop(self) {
            self.shutdown.cancel();
            if let Err(err) = self.task.await {
                eprintln!("mock LocalAPI server task join failed: {err}");
            }
            drop(self.dir);
        }
    }

    async fn mock_status(State(state): State<MockLocalApiState>) -> (StatusCode, String) {
        *state
            .status_requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner) += 1;
        if let Some(custom) = state.status_override.lock().await.clone() {
            return custom;
        }
        let backend_state = state.backend_state.lock().await.clone();
        let domains = state.cert_domains.lock().await.clone();
        let body = match backend_state {
            Some(backend) => serde_json::json!({
                "BackendState": backend,
                "CertDomains": domains,
            })
            .to_string(),
            None => serde_json::json!({ "CertDomains": domains }).to_string(),
        };
        (StatusCode::OK, body)
    }

    async fn mock_cert(
        State(state): State<MockLocalApiState>,
        AxumPath(domain): AxumPath<String>,
        Query(query): Query<HashMap<String, String>>,
    ) -> (StatusCode, String) {
        assert!(!domain.is_empty());
        assert_eq!(query.get("type").map(String::as_str), Some("pair"));
        *state
            .cert_requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner) += 1;
        let gate = state.cert_gate.lock().await.take();
        if let Some(CertGate {
            entered_tx,
            release_rx,
        }) = gate
        {
            if entered_tx.send(()).is_err() {
                debug!("mock cert entry receiver dropped");
            }
            if release_rx.await.is_err() {
                debug!("mock cert release sender dropped");
            }
        }
        let response = {
            let mut queue = state.cert_responses.lock().await;
            if queue.len() > 1 {
                queue.remove(0)
            } else {
                queue.first().cloned().unwrap_or((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    String::from("no fixture"),
                ))
            }
        };
        state.cert_fetched_notify.notify_waiters();
        response
    }

    async fn poll_once<F: Future + Unpin>(future: &mut F) -> Option<F::Output> {
        std::future::poll_fn(
            |cx: &mut Context<'_>| match Pin::new(&mut *future).poll(cx) {
                Poll::Ready(val) => Poll::Ready(Some(val)),
                Poll::Pending => Poll::Ready(None),
            },
        )
        .await
    }

    async fn resolve_sni_for_test(
        resolver: &TailscaleTlsResolver,
        raw_sni: &str,
    ) -> ResolveOutcome {
        let Some(domain) = normalize_tailscale_domain(raw_sni) else {
            return ResolveOutcome::FallbackSilent;
        };
        resolver.resolve_for_domain(&domain).await
    }

    fn explicit_socket(path: PathBuf) -> TailscaleSocketConfig {
        TailscaleSocketConfig {
            path,
            explicit: true,
        }
    }

    fn default_socket(path: PathBuf) -> TailscaleSocketConfig {
        TailscaleSocketConfig {
            path,
            explicit: false,
        }
    }

    fn expect_cert(outcome: ResolveOutcome) -> Result<Arc<ServerConfig>, &'static str> {
        match outcome {
            ResolveOutcome::Cert(config) => Ok(config),
            ResolveOutcome::FallbackSilent | ResolveOutcome::FallbackWithIssue { .. } => {
                Err("expected Tailscale certificate")
            }
        }
    }

    fn clear_cert_domains_cache(resolver: &TailscaleTlsResolver) {
        let mut inner = resolver
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        inner.cert_domains = None;
    }

    #[test]
    fn strict_sni_validation_normalizes_and_rejects_invalid_domains() {
        assert_eq!(
            normalize_tailscale_domain("Box.Tail1234.TS.NET."),
            Some(String::from("box.tail1234.ts.net"))
        );
        assert_eq!(
            normalize_tailscale_domain("box.tail1234.ts.net"),
            Some(String::from("box.tail1234.ts.net"))
        );
        assert_eq!(normalize_tailscale_domain("box.tail1234.ts.net.."), None);
        assert_eq!(normalize_tailscale_domain(".ts.net"), None);
        assert_eq!(normalize_tailscale_domain("ts.net"), None);
        assert_eq!(normalize_tailscale_domain("example.com"), None);
        assert_eq!(normalize_tailscale_domain("../etc/passwd.ts.net"), None);
        assert_eq!(normalize_tailscale_domain("a/b.ts.net"), None);
        assert_eq!(normalize_tailscale_domain("a?x=1.ts.net"), None);
        assert_eq!(normalize_tailscale_domain("a#frag.ts.net"), None);
        assert_eq!(normalize_tailscale_domain("a b.ts.net"), None);
        assert_eq!(normalize_tailscale_domain("a\nb.ts.net"), None);
        assert_eq!(normalize_tailscale_domain("a..b.ts.net"), None);
        assert_eq!(normalize_tailscale_domain("localhost"), None);
        assert_eq!(normalize_tailscale_domain("127.0.0.1"), None);
        assert_eq!(normalize_tailscale_domain("100.64.1.2"), None);
    }

    #[test]
    fn parse_cert_pair_rejects_san_mismatch_not_yet_valid_and_expired_cert()
    -> Result<(), Box<dyn Error>> {
        let now = OffsetDateTime::now_utc();
        let wrong_san = make_cert_chain(
            "other.tailnet.ts.net",
            now - TimeDuration::hours(1),
            now + TimeDuration::days(60),
        )?;
        let mismatch =
            parse_cert_pair_bundle(wrong_san.bundle_pem.as_bytes(), "box.tailnet.ts.net");
        assert!(matches!(
            mismatch,
            Err(CertPairParseError::DomainMismatch { ref expected_domain })
                if expected_domain == "box.tailnet.ts.net"
        ));

        let future_chain = make_cert_chain(
            "box.tailnet.ts.net",
            now + TimeDuration::hours(1),
            now + TimeDuration::days(60),
        )?;
        let not_yet_valid =
            parse_cert_pair_bundle(future_chain.bundle_pem.as_bytes(), "box.tailnet.ts.net");
        assert!(matches!(
            not_yet_valid,
            Err(CertPairParseError::NotYetValid)
        ));

        let expired_chain = make_cert_chain(
            "box.tailnet.ts.net",
            now - TimeDuration::days(30),
            now - TimeDuration::minutes(1),
        )?;
        let expired =
            parse_cert_pair_bundle(expired_chain.bundle_pem.as_bytes(), "box.tailnet.ts.net");
        assert!(matches!(expired, Err(CertPairParseError::AlreadyExpired)));

        let valid_chain = make_cert_chain(
            "BOX.tailnet.ts.net",
            now - TimeDuration::hours(1),
            now + TimeDuration::days(60),
        )?;
        assert!(
            parse_cert_pair_bundle(valid_chain.bundle_pem.as_bytes(), "box.tailnet.ts.net").is_ok()
        );
        Ok(())
    }

    #[tokio::test]
    async fn localapi_enforces_one_mib_response_body_limit() -> Result<(), Box<dyn Error>> {
        let mock = MockLocalApiServer::start(vec!["box.tailnet.ts.net"])?;
        let oversized = "A".repeat(MAX_LOCALAPI_RESPONSE_BYTES + 1024);
        mock.state
            .cert_responses
            .lock()
            .await
            .push((StatusCode::OK, oversized));

        let bus = Arc::new(RecordingBus::default());
        let state = Arc::new(TailscaleTlsState::new(bus));
        let shutdown = CancellationToken::new();
        let resolver = TailscaleTlsResolver::new(
            explicit_socket(mock.socket_path.clone()),
            Arc::clone(&state),
            shutdown.clone(),
        );

        let outcome = resolver.resolve_for_domain("box.tailnet.ts.net").await;
        assert!(matches!(
            outcome,
            ResolveOutcome::FallbackWithIssue {
                issue: TailscaleTlsIssue::ProvisioningFailed {
                    ref domain,
                    serving: TailscaleTlsServingModeWire::FallbackSelfSigned,
                },
                issue_changed: true,
            } if domain == "box.tailnet.ts.net"
        ));
        let issue = state
            .snapshot(true)
            .tailscale_issue
            .ok_or("expected ProvisioningFailed issue")?;
        assert_eq!(issue.kind, TailscaleTlsIssueKindWire::ProvisioningFailed);
        assert_eq!(issue.domain.as_deref(), Some("box.tailnet.ts.net"));

        resolver.shutdown().await;
        mock.stop().await;
        Ok(())
    }

    #[tokio::test]
    async fn provisions_chain_coalesces_concurrent_requests_and_caches()
    -> Result<(), Box<dyn Error>> {
        let mock = MockLocalApiServer::start(vec!["Node.Tailnet.ts.net."])?;
        let now = OffsetDateTime::now_utc();
        let chain = make_cert_chain(
            "node.tailnet.ts.net",
            now - TimeDuration::hours(1),
            now + TimeDuration::days(60),
        )?;
        mock.state
            .cert_responses
            .lock()
            .await
            .push((StatusCode::OK, chain.bundle_pem));

        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        *mock.state.cert_gate.lock().await = Some(CertGate {
            entered_tx,
            release_rx,
        });

        let bus = Arc::new(RecordingBus::default());
        let state = Arc::new(TailscaleTlsState::new(bus));
        let shutdown = CancellationToken::new();
        let resolver = TailscaleTlsResolver::new(
            explicit_socket(mock.socket_path.clone()),
            Arc::clone(&state),
            shutdown.clone(),
        );

        let domain = normalize_tailscale_domain("NODE.tailnet.ts.net.")
            .ok_or("expected normalized Tailscale domain")?;
        let r1 = resolver.clone();
        let h1 = tokio::spawn(async move { r1.resolve_for_domain(&domain).await });

        entered_rx.await?;

        let mut f2 = Box::pin(resolve_sni_for_test(&resolver, "node.tailnet.ts.net"));
        let mut f3 = Box::pin(resolve_sni_for_test(&resolver, "node.TAILNET.ts.net"));
        assert!(poll_once(&mut f2).await.is_none());
        assert!(poll_once(&mut f3).await.is_none());

        release_tx
            .send(())
            .map_err(|()| "failed to release cert gate")?;

        let c1 = expect_cert(h1.await?)?;
        let c2 = expect_cert(f2.await)?;
        let c3 = expect_cert(f3.await)?;
        assert!(Arc::ptr_eq(&c1, &c2));
        assert!(Arc::ptr_eq(&c2, &c3));
        assert_eq!(mock.state.cert_request_count(), 1);
        assert_eq!(state.snapshot(true).tailscale_issue, None);

        let c4 = expect_cert(resolver.resolve_for_domain("node.tailnet.ts.net").await)?;
        assert!(Arc::ptr_eq(&c1, &c4));
        assert_eq!(mock.state.cert_request_count(), 1);

        resolver.shutdown().await;
        mock.stop().await;
        Ok(())
    }

    #[tokio::test]
    async fn proactive_renewal_serves_valid_cert_and_refreshes_before_expiry()
    -> Result<(), Box<dyn Error>> {
        let mock = MockLocalApiServer::start(vec!["renew.tailnet.ts.net"])?;
        let now = OffsetDateTime::now_utc();
        let near_expiry = make_cert_chain(
            "renew.tailnet.ts.net",
            now - TimeDuration::hours(25),
            now + TimeDuration::hours(5),
        )?;
        let fresh = make_cert_chain(
            "renew.tailnet.ts.net",
            now - TimeDuration::hours(1),
            now + TimeDuration::days(89),
        )?;
        {
            let mut queue = mock.state.cert_responses.lock().await;
            queue.push((StatusCode::OK, near_expiry.bundle_pem));
            queue.push((StatusCode::OK, fresh.bundle_pem));
        }

        let bus = Arc::new(RecordingBus::default());
        let state = Arc::new(TailscaleTlsState::new(bus));
        let shutdown = CancellationToken::new();
        let resolver = TailscaleTlsResolver::new(
            explicit_socket(mock.socket_path.clone()),
            Arc::clone(&state),
            shutdown.clone(),
        );

        let first = expect_cert(resolver.resolve_for_domain("renew.tailnet.ts.net").await)?;
        assert_eq!(mock.state.cert_request_count(), 1);

        let notified = mock.state.cert_fetched_notify.notified();
        let second = expect_cert(resolver.resolve_for_domain("renew.tailnet.ts.net").await)?;
        assert!(Arc::ptr_eq(&first, &second));
        notified.await;
        resolver.shutdown().await;

        let third = expect_cert(resolver.resolve_for_domain("renew.tailnet.ts.net").await)?;
        assert!(!Arc::ptr_eq(&first, &third));
        assert_eq!(mock.state.cert_request_count(), 2);

        let fourth = expect_cert(resolver.resolve_for_domain("renew.tailnet.ts.net").await)?;
        assert!(Arc::ptr_eq(&third, &fourth));
        assert_eq!(mock.state.cert_request_count(), 2);

        mock.stop().await;
        Ok(())
    }

    #[tokio::test]
    async fn proactive_renewal_avoids_refetch_storm_when_not_after_is_unchanged()
    -> Result<(), Box<dyn Error>> {
        let mock = MockLocalApiServer::start(vec!["storm.tailnet.ts.net"])?;
        let now = OffsetDateTime::now_utc();
        let near_expiry = make_cert_chain(
            "storm.tailnet.ts.net",
            now - TimeDuration::hours(25),
            now + TimeDuration::hours(5),
        )?;
        mock.state
            .cert_responses
            .lock()
            .await
            .push((StatusCode::OK, near_expiry.bundle_pem));

        let bus = Arc::new(RecordingBus::default());
        let state = Arc::new(TailscaleTlsState::new(bus));
        let shutdown = CancellationToken::new();
        let resolver = TailscaleTlsResolver::new(
            explicit_socket(mock.socket_path.clone()),
            Arc::clone(&state),
            shutdown.clone(),
        );

        let first = expect_cert(resolver.resolve_for_domain("storm.tailnet.ts.net").await)?;
        assert_eq!(mock.state.cert_request_count(), 1);

        let notified = mock.state.cert_fetched_notify.notified();
        let second = expect_cert(resolver.resolve_for_domain("storm.tailnet.ts.net").await)?;
        assert!(Arc::ptr_eq(&first, &second));
        notified.await;
        resolver.shutdown().await;
        assert_eq!(mock.state.cert_request_count(), 2);

        let refreshed = expect_cert(resolver.resolve_for_domain("storm.tailnet.ts.net").await)?;
        for _ in 0..5 {
            let served = expect_cert(resolver.resolve_for_domain("storm.tailnet.ts.net").await)?;
            assert!(Arc::ptr_eq(&refreshed, &served));
        }
        assert_eq!(mock.state.cert_request_count(), 2);

        mock.stop().await;
        Ok(())
    }

    #[tokio::test]
    async fn proactive_renewal_failure_reports_serving_existing_certificate()
    -> Result<(), Box<dyn Error>> {
        let mock = MockLocalApiServer::start(vec!["renew-fail.tailnet.ts.net"])?;
        let now = OffsetDateTime::now_utc();
        let near_expiry = make_cert_chain(
            "renew-fail.tailnet.ts.net",
            now - TimeDuration::hours(25),
            now + TimeDuration::hours(5),
        )?;
        {
            let mut queue = mock.state.cert_responses.lock().await;
            queue.push((StatusCode::OK, near_expiry.bundle_pem));
            queue.push((StatusCode::INTERNAL_SERVER_ERROR, String::from("acme err")));
        }

        let bus = Arc::new(RecordingBus::default());
        let state = Arc::new(TailscaleTlsState::new(bus));
        let shutdown = CancellationToken::new();
        let resolver = TailscaleTlsResolver::new(
            explicit_socket(mock.socket_path.clone()),
            Arc::clone(&state),
            shutdown.clone(),
        );

        let first = expect_cert(
            resolver
                .resolve_for_domain("renew-fail.tailnet.ts.net")
                .await,
        )?;
        let notified = mock.state.cert_fetched_notify.notified();
        let second = expect_cert(
            resolver
                .resolve_for_domain("renew-fail.tailnet.ts.net")
                .await,
        )?;
        assert!(Arc::ptr_eq(&first, &second));
        notified.await;
        resolver.shutdown().await;

        let issue = state
            .snapshot(true)
            .tailscale_issue
            .ok_or("expected renewal failure issue")?;
        assert_eq!(issue.kind, TailscaleTlsIssueKindWire::ProvisioningFailed);
        assert_eq!(issue.domain.as_deref(), Some("renew-fail.tailnet.ts.net"));
        assert_eq!(
            issue.serving,
            TailscaleTlsServingModeWire::ExistingCertificate
        );

        mock.stop().await;
        Ok(())
    }

    #[tokio::test]
    async fn leader_cancellation_wakes_followers_without_overwriting_issue()
    -> Result<(), Box<dyn Error>> {
        let mock = MockLocalApiServer::start(vec!["cancel.tailnet.ts.net"])?;
        let now = OffsetDateTime::now_utc();
        let chain = make_cert_chain(
            "cancel.tailnet.ts.net",
            now - TimeDuration::hours(1),
            now + TimeDuration::days(60),
        )?;
        mock.state
            .cert_responses
            .lock()
            .await
            .push((StatusCode::OK, chain.bundle_pem));

        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        *mock.state.cert_gate.lock().await = Some(CertGate {
            entered_tx,
            release_rx,
        });

        let bus = Arc::new(RecordingBus::default());
        let state = Arc::new(TailscaleTlsState::new(bus));
        let prior_timeout = TailscaleTlsIssue::ProvisioningTimedOut {
            domain: String::from("cancel.tailnet.ts.net"),
            serving: TailscaleTlsServingModeWire::FallbackSelfSigned,
        };
        assert!(state.record_issue(prior_timeout.clone()));

        let shutdown = CancellationToken::new();
        let resolver = TailscaleTlsResolver::new(
            explicit_socket(mock.socket_path.clone()),
            Arc::clone(&state),
            shutdown.clone(),
        );

        let leader_resolver = resolver.clone();
        let leader = tokio::spawn(async move {
            leader_resolver
                .resolve_for_domain("cancel.tailnet.ts.net")
                .await
        });
        entered_rx.await?;

        let mut follower = Box::pin(resolver.resolve_for_domain("cancel.tailnet.ts.net"));
        assert!(poll_once(&mut follower).await.is_none());

        leader.abort();
        assert!(leader.await.is_err());

        let follower_outcome = follower.await;
        assert!(matches!(follower_outcome, ResolveOutcome::FallbackSilent));
        drop(release_tx);
        assert_eq!(
            state.snapshot(true).tailscale_issue,
            Some(prior_timeout.to_dto())
        );

        let recovered = expect_cert(resolver.resolve_for_domain("cancel.tailnet.ts.net").await)?;
        let cached = expect_cert(resolver.resolve_for_domain("cancel.tailnet.ts.net").await)?;
        assert!(Arc::ptr_eq(&recovered, &cached));
        assert_eq!(state.snapshot(true).tailscale_issue, None);

        resolver.shutdown().await;
        mock.stop().await;
        Ok(())
    }

    #[tokio::test]
    async fn unauthorized_sni_falls_back_silently_without_banner_spoofing_or_map_growth()
    -> Result<(), Box<dyn Error>> {
        let mock = MockLocalApiServer::start(vec!["alpha.tailnet.ts.net", "beta.tailnet.ts.net"])?;
        let now = OffsetDateTime::now_utc();
        let alpha_chain = make_cert_chain(
            "alpha.tailnet.ts.net",
            now - TimeDuration::hours(1),
            now + TimeDuration::days(60),
        )?;
        mock.state
            .cert_responses
            .lock()
            .await
            .push((StatusCode::OK, alpha_chain.bundle_pem));

        let bus = Arc::new(RecordingBus::default());
        let state = Arc::new(TailscaleTlsState::new(bus.clone()));
        let shutdown = CancellationToken::new();
        let resolver = TailscaleTlsResolver::new(
            explicit_socket(mock.socket_path.clone()),
            Arc::clone(&state),
            shutdown.clone(),
        );

        for idx in 0..25 {
            let sni = format!("attacker{idx}.tailnet.ts.net");
            let outcome = resolve_sni_for_test(&resolver, &sni).await;
            assert!(matches!(outcome, ResolveOutcome::FallbackSilent));
        }
        assert!(matches!(
            resolve_sni_for_test(&resolver, "../evil.ts.net").await,
            ResolveOutcome::FallbackSilent
        ));
        assert_eq!(mock.state.status_request_count(), 1);
        assert_eq!(mock.state.cert_request_count(), 0);
        assert_eq!(state.snapshot(true).tailscale_issue, None);
        assert!(bus.take_signals().is_empty());
        {
            let inner = resolver
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            assert!(inner.recent_failures.is_empty());
            assert!(inner.cache.is_empty());
            assert!(inner.in_flight.is_empty());
        }

        let alpha_cert = expect_cert(resolver.resolve_for_domain("alpha.tailnet.ts.net").await)?;

        let beta_issue = TailscaleTlsIssue::CertPermissionDenied {
            domain: String::from("beta.tailnet.ts.net"),
            serving: TailscaleTlsServingModeWire::FallbackSelfSigned,
        };
        assert!(state.record_issue(beta_issue.clone()));
        assert_eq!(bus.take_signals().len(), 1);

        let cached_alpha = expect_cert(resolver.resolve_for_domain("alpha.tailnet.ts.net").await)?;
        assert!(Arc::ptr_eq(&alpha_cert, &cached_alpha));
        assert_eq!(
            state.snapshot(true).tailscale_issue,
            Some(beta_issue.to_dto())
        );

        let attacker_again = resolve_sni_for_test(&resolver, "spoof.tailnet.ts.net").await;
        assert!(matches!(attacker_again, ResolveOutcome::FallbackSilent));
        assert_eq!(
            state.snapshot(true).tailscale_issue,
            Some(beta_issue.to_dto())
        );
        assert!(bus.take_signals().is_empty());

        resolver.shutdown().await;
        mock.stop().await;
        Ok(())
    }

    #[tokio::test]
    async fn cache_hit_does_not_clear_unrelated_node_level_issue() -> Result<(), Box<dyn Error>> {
        let mock = MockLocalApiServer::start(vec!["alpha.tailnet.ts.net"])?;
        let now = OffsetDateTime::now_utc();
        let alpha_chain = make_cert_chain(
            "alpha.tailnet.ts.net",
            now - TimeDuration::hours(1),
            now + TimeDuration::days(60),
        )?;
        mock.state
            .cert_responses
            .lock()
            .await
            .push((StatusCode::OK, alpha_chain.bundle_pem));

        let bus = Arc::new(RecordingBus::default());
        let state = Arc::new(TailscaleTlsState::new(bus.clone()));
        let shutdown = CancellationToken::new();
        let resolver = TailscaleTlsResolver::new(
            explicit_socket(mock.socket_path.clone()),
            Arc::clone(&state),
            shutdown.clone(),
        );

        let initial_cert = expect_cert(resolver.resolve_for_domain("alpha.tailnet.ts.net").await)?;
        assert_eq!(state.snapshot(true).tailscale_issue, None);

        let node_issue = TailscaleTlsIssue::DaemonNotRunning {
            serving: TailscaleTlsServingModeWire::FallbackSelfSigned,
        };
        assert!(state.record_issue(node_issue.clone()));
        assert_eq!(bus.take_signals().len(), 1);

        let cached_cert = expect_cert(resolver.resolve_for_domain("alpha.tailnet.ts.net").await)?;
        assert!(Arc::ptr_eq(&initial_cert, &cached_cert));
        assert_eq!(
            state.snapshot(true).tailscale_issue,
            Some(node_issue.to_dto())
        );
        assert!(bus.take_signals().is_empty());

        resolver.shutdown().await;
        mock.stop().await;
        Ok(())
    }

    #[tokio::test]
    async fn non_tailscale_host_with_absent_default_socket_falls_back_silently_without_banner()
    -> Result<(), Box<dyn Error>> {
        let dir = TempSocketDir::new("beamshift-ts-absent-default")?;
        let missing_socket = dir.socket_path();
        let bus = Arc::new(RecordingBus::default());
        let state = Arc::new(TailscaleTlsState::new(bus.clone()));
        let shutdown = CancellationToken::new();
        let resolver = TailscaleTlsResolver::new(
            default_socket(missing_socket),
            Arc::clone(&state),
            shutdown.clone(),
        );

        for domain in ["spoof1.tailnet.ts.net", "spoof2.tailnet.ts.net"] {
            assert!(matches!(
                resolver.resolve_for_domain(domain).await,
                ResolveOutcome::FallbackSilent
            ));
        }
        assert_eq!(state.snapshot(true).tailscale_issue, None);
        assert!(bus.take_signals().is_empty());

        resolver.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn records_403_cert_permission_issue_and_coalesces_failure_burst()
    -> Result<(), Box<dyn Error>> {
        let mock = MockLocalApiServer::start(vec!["box.tailnet.ts.net"])?;
        mock.state
            .cert_responses
            .lock()
            .await
            .push((StatusCode::FORBIDDEN, String::from("access denied")));

        let bus = Arc::new(RecordingBus::default());
        let state = Arc::new(TailscaleTlsState::new(bus.clone()));
        let shutdown = CancellationToken::new();
        let resolver = TailscaleTlsResolver::new(
            explicit_socket(mock.socket_path.clone()),
            Arc::clone(&state),
            shutdown.clone(),
        );

        assert!(matches!(
            resolver.resolve_for_domain("box.tailnet.ts.net").await,
            ResolveOutcome::FallbackWithIssue {
                issue_changed: true,
                ..
            }
        ));
        assert!(matches!(
            resolver.resolve_for_domain("box.tailnet.ts.net").await,
            ResolveOutcome::FallbackWithIssue {
                issue_changed: false,
                ..
            }
        ));
        assert_eq!(mock.state.cert_request_count(), 1);

        let snapshot = state.snapshot(true);
        let issue = snapshot
            .tailscale_issue
            .ok_or("expected recorded Tailscale issue")?;
        assert_eq!(issue.kind, TailscaleTlsIssueKindWire::CertPermissionDenied);
        assert_eq!(issue.domain.as_deref(), Some("box.tailnet.ts.net"));
        assert_eq!(
            issue.serving,
            TailscaleTlsServingModeWire::FallbackSelfSigned
        );

        let signals = bus.take_signals();
        assert_eq!(
            signals,
            vec![ChangeSignal::scoped(
                ChangeTopic::HostTls,
                ChangeScope::HostNetwork
            )]
        );

        resolver.shutdown().await;
        mock.stop().await;
        Ok(())
    }

    #[tokio::test]
    async fn backend_state_not_running_and_status_errors_do_not_claim_https_disabled()
    -> Result<(), Box<dyn Error>> {
        let mock = MockLocalApiServer::start(Vec::new())?;
        let bus = Arc::new(RecordingBus::default());
        let state = Arc::new(TailscaleTlsState::new(bus.clone()));
        let shutdown = CancellationToken::new();
        let resolver = TailscaleTlsResolver::new(
            explicit_socket(mock.socket_path.clone()),
            Arc::clone(&state),
            shutdown.clone(),
        );

        *mock.state.backend_state.lock().await = Some(String::from("Stopped"));
        assert!(matches!(
            resolver.resolve_for_domain("node.tailnet.ts.net").await,
            ResolveOutcome::FallbackWithIssue {
                issue: TailscaleTlsIssue::DaemonNotRunning { .. },
                issue_changed: true,
            }
        ));
        let stopped_issue = state
            .snapshot(true)
            .tailscale_issue
            .ok_or("expected DaemonNotRunning issue")?;
        assert_eq!(
            stopped_issue.kind,
            TailscaleTlsIssueKindWire::DaemonNotRunning
        );
        assert_eq!(stopped_issue.domain, None);

        *mock.state.status_override.lock().await = Some((
            StatusCode::INTERNAL_SERVER_ERROR,
            String::from("daemon error"),
        ));
        clear_cert_domains_cache(&resolver);
        assert!(matches!(
            resolver.resolve_for_domain("node.tailnet.ts.net").await,
            ResolveOutcome::FallbackWithIssue {
                issue: TailscaleTlsIssue::StatusUnavailable { .. },
                issue_changed: true,
            }
        ));
        let status_err_issue = state
            .snapshot(true)
            .tailscale_issue
            .ok_or("expected StatusUnavailable issue")?;
        assert_eq!(
            status_err_issue.kind,
            TailscaleTlsIssueKindWire::StatusUnavailable
        );

        *mock.state.status_override.lock().await = None;
        *mock.state.backend_state.lock().await = None;
        clear_cert_domains_cache(&resolver);
        assert!(matches!(
            resolver.resolve_for_domain("node.tailnet.ts.net").await,
            ResolveOutcome::FallbackWithIssue {
                issue: TailscaleTlsIssue::StatusUnavailable { .. },
                issue_changed: false,
            }
        ));

        resolver.shutdown().await;
        mock.stop().await;
        Ok(())
    }

    #[tokio::test]
    async fn records_https_disabled_and_clears_on_success() -> Result<(), Box<dyn Error>> {
        let mock = MockLocalApiServer::start(Vec::new())?;
        let bus = Arc::new(RecordingBus::default());
        let state = Arc::new(TailscaleTlsState::new(bus.clone()));
        let shutdown = CancellationToken::new();
        let resolver = TailscaleTlsResolver::new(
            explicit_socket(mock.socket_path.clone()),
            Arc::clone(&state),
            shutdown.clone(),
        );

        let disabled = resolver.resolve_for_domain("disabled.tailnet.ts.net").await;
        assert!(matches!(
            disabled,
            ResolveOutcome::FallbackWithIssue {
                issue_changed: true,
                ..
            }
        ));
        let disabled_issue = state
            .snapshot(true)
            .tailscale_issue
            .ok_or("expected HttpsDisabled issue")?;
        assert_eq!(
            disabled_issue.kind,
            TailscaleTlsIssueKindWire::HttpsDisabled
        );
        assert_eq!(disabled_issue.domain, None);
        assert_eq!(bus.take_signals().len(), 1);

        *mock.state.cert_domains.lock().await = vec![String::from("good.tailnet.ts.net")];
        clear_cert_domains_cache(&resolver);

        let now = OffsetDateTime::now_utc();
        let chain = make_cert_chain(
            "good.tailnet.ts.net",
            now - TimeDuration::hours(1),
            now + TimeDuration::days(60),
        )?;
        mock.state
            .cert_responses
            .lock()
            .await
            .push((StatusCode::OK, chain.bundle_pem));

        let ok_config = expect_cert(resolver.resolve_for_domain("good.tailnet.ts.net").await)?;
        let cached = expect_cert(resolver.resolve_for_domain("good.tailnet.ts.net").await)?;
        assert!(Arc::ptr_eq(&ok_config, &cached));
        assert_eq!(state.snapshot(true).tailscale_issue, None);
        assert_eq!(
            bus.take_signals(),
            vec![ChangeSignal::scoped(
                ChangeTopic::HostTls,
                ChangeScope::HostNetwork
            )]
        );

        resolver.shutdown().await;
        mock.stop().await;
        Ok(())
    }

    #[test]
    fn maps_socket_permission_denied_io_error_deterministically() {
        let socket_path = PathBuf::from("/var/run/tailscale/tailscaled.sock");
        let err = TailscaleLocalApiError::SocketPermissionDenied {
            socket_path: socket_path.clone(),
            source: io::Error::from(io::ErrorKind::PermissionDenied),
        };
        let node_issue = map_node_localapi_error(
            &socket_path,
            &err,
            TailscaleTlsServingModeWire::FallbackSelfSigned,
        );
        assert_eq!(
            node_issue,
            TailscaleTlsIssue::SocketPermissionDenied {
                socket_path: socket_path.clone(),
                serving: TailscaleTlsServingModeWire::FallbackSelfSigned,
            }
        );

        let cert_issue = map_cert_fetch_error(
            "box.tailnet.ts.net",
            &socket_path,
            &CertFetchError::LocalApi(err),
            TailscaleTlsServingModeWire::ExistingCertificate,
        );
        assert_eq!(
            cert_issue,
            TailscaleTlsIssue::SocketPermissionDenied {
                socket_path,
                serving: TailscaleTlsServingModeWire::ExistingCertificate,
            }
        );
    }

    #[tokio::test]
    async fn missing_socket_and_permission_denied_record_and_clear_issues()
    -> Result<(), Box<dyn Error>> {
        let dir = TempSocketDir::new("beamshift-ts-missing")?;
        let socket_path = dir.socket_path();
        let bus = Arc::new(RecordingBus::default());
        let state = Arc::new(TailscaleTlsState::new(bus.clone()));
        let shutdown = CancellationToken::new();
        let resolver = TailscaleTlsResolver::new(
            explicit_socket(socket_path.clone()),
            Arc::clone(&state),
            shutdown.clone(),
        );

        assert!(matches!(
            resolver.resolve_for_domain("box.tailnet.ts.net").await,
            ResolveOutcome::FallbackWithIssue {
                issue_changed: true,
                ..
            }
        ));
        let unavailable = state
            .snapshot(true)
            .tailscale_issue
            .ok_or("expected SocketUnavailable issue")?;
        assert_eq!(
            unavailable.kind,
            TailscaleTlsIssueKindWire::SocketUnavailable
        );
        assert_eq!(
            unavailable.socket_path.as_deref(),
            Some(socket_path.to_string_lossy().as_ref())
        );

        let mock =
            MockLocalApiServer::start_at(dir, socket_path.clone(), vec!["box.tailnet.ts.net"])?;
        *mock.state.status_override.lock().await =
            Some((StatusCode::FORBIDDEN, String::from("peer not permitted")));
        clear_cert_domains_cache(&resolver);

        assert!(matches!(
            resolver.resolve_for_domain("box.tailnet.ts.net").await,
            ResolveOutcome::FallbackWithIssue {
                issue_changed: true,
                ..
            }
        ));
        let denied = state
            .snapshot(true)
            .tailscale_issue
            .ok_or("expected SocketPermissionDenied issue")?;
        assert_eq!(
            denied.kind,
            TailscaleTlsIssueKindWire::SocketPermissionDenied
        );
        assert_eq!(
            denied.socket_path.as_deref(),
            Some(socket_path.to_string_lossy().as_ref())
        );

        *mock.state.status_override.lock().await = None;
        clear_cert_domains_cache(&resolver);
        let now = OffsetDateTime::now_utc();
        let chain = make_cert_chain(
            "box.tailnet.ts.net",
            now - TimeDuration::hours(1),
            now + TimeDuration::days(60),
        )?;
        mock.state
            .cert_responses
            .lock()
            .await
            .push((StatusCode::OK, chain.bundle_pem));

        let recovered = expect_cert(resolver.resolve_for_domain("box.tailnet.ts.net").await)?;
        let cached = expect_cert(resolver.resolve_for_domain("box.tailnet.ts.net").await)?;
        assert!(Arc::ptr_eq(&recovered, &cached));
        assert_eq!(state.snapshot(true).tailscale_issue, None);

        resolver.shutdown().await;
        mock.stop().await;
        Ok(())
    }

    fn build_test_tls_connector(
        ca_der: CertificateDer<'static>,
    ) -> Result<TlsConnector, Box<dyn Error>> {
        let mut roots = RootCertStore::empty();
        roots.add(ca_der)?;
        let client =
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()?
                .with_root_certificates(roots)
                .with_no_client_auth();
        Ok(TlsConnector::from(Arc::new(client)))
    }

    async fn quic_handshake(
        trusted_ca: &CertificateDer<'static>,
        address: std::net::SocketAddr,
        server_name: &str,
    ) -> Result<Result<quinn::Connection, quinn::ConnectionError>, Box<dyn Error>> {
        let mut roots = RootCertStore::empty();
        roots.add(trusted_ca.clone())?;
        let mut tls =
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()?
                .with_root_certificates(roots)
                .with_no_client_auth();
        tls.alpn_protocols = vec![b"h3".to_vec()];
        let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls)?;
        let endpoint = quinn::Endpoint::client("127.0.0.1:0".parse()?)?;
        let config = quinn::ClientConfig::new(Arc::new(crypto));
        Ok(endpoint.connect_with(config, address, server_name)?.await)
    }

    #[tokio::test]
    async fn warmup_caches_node_certificates_without_reporting_unused_tailscale()
    -> Result<(), Box<dyn Error>> {
        const DOMAIN: &str = "box.tailnet.ts.net";
        let mock = MockLocalApiServer::start(vec![DOMAIN])?;
        let now = OffsetDateTime::now_utc();
        let chain = make_cert_chain(
            DOMAIN,
            now - TimeDuration::hours(1),
            now + TimeDuration::days(60),
        )?;
        mock.state
            .cert_responses
            .lock()
            .await
            .push((StatusCode::OK, chain.bundle_pem));
        let state = Arc::new(TailscaleTlsState::new(Arc::new(RecordingBus::default())));
        let resolver = TailscaleTlsResolver::new(
            explicit_socket(mock.socket_path.clone()),
            Arc::clone(&state),
            CancellationToken::new(),
        );

        *mock.state.backend_state.lock().await = Some(String::from("Stopped"));
        resolver.warm_certificates();
        resolver.shutdown().await;
        assert!(resolver.cached_server_config(DOMAIN).is_none());
        assert_eq!(state.snapshot(true).tailscale_issue, None);

        *mock.state.backend_state.lock().await = Some(String::from(BACKEND_STATE_RUNNING));
        resolver.warm_certificates();
        resolver.shutdown().await;
        assert!(resolver.cached_server_config(DOMAIN).is_some());
        assert_eq!(mock.state.cert_request_count(), 1);

        mock.stop().await;
        Ok(())
    }

    #[tokio::test]
    async fn expired_certificate_is_refetched_once_in_the_background() -> Result<(), Box<dyn Error>>
    {
        const DOMAIN: &str = "box.tailnet.ts.net";
        let mock = MockLocalApiServer::start(vec![DOMAIN])?;
        let now = OffsetDateTime::now_utc();
        let chain = make_cert_chain(
            DOMAIN,
            now - TimeDuration::hours(1),
            now + TimeDuration::days(60),
        )?;
        let mut expired = parse_cert_pair_bundle(chain.bundle_pem.as_bytes(), DOMAIN)?;
        expired.not_after = now - TimeDuration::minutes(1);
        mock.state
            .cert_responses
            .lock()
            .await
            .push((StatusCode::OK, chain.bundle_pem));
        let resolver = TailscaleTlsResolver::new(
            explicit_socket(mock.socket_path.clone()),
            Arc::new(TailscaleTlsState::new(Arc::new(RecordingBus::default()))),
            CancellationToken::new(),
        );
        let previous = resolver
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .cache
            .insert(DOMAIN.to_owned(), expired);
        assert!(previous.is_none());

        for _ in 0..5 {
            assert!(
                resolver
                    .cached_or_refreshing_server_config(DOMAIN)
                    .is_none()
            );
        }
        assert_eq!(resolver.refresh_tasks.len(), 1);
        resolver.shutdown().await;
        assert!(
            resolver
                .cached_or_refreshing_server_config(DOMAIN)
                .is_some()
        );
        assert_eq!(mock.state.cert_request_count(), 1);

        mock.stop().await;
        Ok(())
    }

    #[tokio::test]
    async fn quic_fetches_missing_tailscale_cert_and_falls_back_for_other_names()
    -> Result<(), Box<dyn Error>> {
        const DOMAIN: &str = "box.tailnet.ts.net";
        let mock = MockLocalApiServer::start(vec![DOMAIN])?;
        *mock.state.backend_state.lock().await = Some(String::from("Stopped"));
        let now = OffsetDateTime::now_utc();
        let not_before = now - TimeDuration::hours(1);
        let not_after = now + TimeDuration::days(60);
        let tailscale_chain = make_cert_chain(DOMAIN, not_before, not_after)?;
        mock.state
            .cert_responses
            .lock()
            .await
            .push((StatusCode::OK, tailscale_chain.bundle_pem));
        let fallback_chain = make_cert_chain("localhost", not_before, not_after)?;
        let fallback = parse_cert_pair_bundle(fallback_chain.bundle_pem.as_bytes(), "localhost")?;

        let shutdown = CancellationToken::new();
        let resolver = TailscaleTlsResolver::new(
            explicit_socket(mock.socket_path.clone()),
            Arc::new(TailscaleTlsState::new(Arc::new(RecordingBus::default()))),
            shutdown.clone(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let socket = std::net::UdpSocket::bind("127.0.0.1:0")?;
        let quic_address = socket.local_addr()?;
        let (tcp_handoff, tcp_handoff_rx) = crate::control::TcpListenerHandoff::pair();
        let (udp_handoff, udp_handoff_rx) = crate::control::UdpSocketHandoff::pair();
        let server_task = tokio::spawn(crate::tls::serve_with_handoff(
            listener,
            fallback.config,
            resolver.clone(),
            Router::new(),
            shutdown.clone(),
            tcp_handoff_rx,
            Some(crate::tls::Http3Listener {
                socket,
                handoff_rx: udp_handoff_rx,
            }),
        ));

        let fallback_ca = &fallback_chain.ca_der;
        let tailscale_ca = &tailscale_chain.ca_der;
        drop(quic_handshake(fallback_ca, quic_address, "localhost").await??);
        resolver.shutdown().await;
        assert_eq!(mock.state.cert_request_count(), 0);
        *mock.state.backend_state.lock().await = Some(String::from(BACKEND_STATE_RUNNING));
        assert!(
            quic_handshake(tailscale_ca, quic_address, DOMAIN)
                .await?
                .is_err()
        );
        resolver.shutdown().await;
        assert_eq!(mock.state.cert_request_count(), 1);

        let connection = quic_handshake(tailscale_ca, quic_address, DOMAIN).await??;
        let peer_certificates = connection
            .peer_identity()
            .and_then(|identity| identity.downcast::<Vec<CertificateDer<'static>>>().ok())
            .ok_or("expected peer certificates")?;
        assert_eq!(peer_certificates.len(), 2);
        assert_eq!(mock.state.cert_request_count(), 1);
        drop(connection);
        drop(quic_handshake(fallback_ca, quic_address, "localhost").await??);
        assert!(
            quic_handshake(tailscale_ca, quic_address, "unknown.tailnet.ts.net")
                .await?
                .is_err()
        );
        assert_eq!(mock.state.cert_request_count(), 1);

        shutdown.cancel();
        server_task.await?;
        drop((tcp_handoff, udp_handoff));
        mock.stop().await;
        Ok(())
    }

    #[tokio::test]
    async fn lazy_acceptor_serves_tailscale_cert_for_ts_net_and_self_signed_for_localhost()
    -> Result<(), Box<dyn Error>> {
        let mock = MockLocalApiServer::start(vec!["box.tailnet.ts.net"])?;
        let now = OffsetDateTime::now_utc();
        let ts_chain = make_cert_chain(
            "box.tailnet.ts.net",
            now - TimeDuration::hours(1),
            now + TimeDuration::days(60),
        )?;
        mock.state
            .cert_responses
            .lock()
            .await
            .push((StatusCode::OK, ts_chain.bundle_pem));

        let fallback_chain = make_cert_chain(
            "localhost",
            now - TimeDuration::hours(1),
            now + TimeDuration::days(60),
        )?;
        let fallback_cert =
            parse_cert_pair_bundle(fallback_chain.bundle_pem.as_bytes(), "localhost")?;

        let bus = Arc::new(RecordingBus::default());
        let tls_state = Arc::new(TailscaleTlsState::new(bus));
        let shutdown = CancellationToken::new();
        let resolver = TailscaleTlsResolver::new(
            explicit_socket(mock.socket_path.clone()),
            Arc::clone(&tls_state),
            shutdown.clone(),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let router = Router::new().route("/ping", get(|| async { "pong" }));
        let (handoff_tx, handoff_rx) = crate::control::TcpListenerHandoff::pair();
        let server_task = tokio::spawn(crate::tls::serve_with_handoff(
            listener,
            fallback_cert.config,
            resolver,
            router,
            shutdown.clone(),
            handoff_rx,
            None,
        ));
        drop(handoff_tx);

        let local_connector = build_test_tls_connector(fallback_chain.ca_der)?;
        let tls_local = local_connector
            .connect(
                ServerName::try_from("localhost")?,
                TcpStream::connect(addr).await?,
            )
            .await?;
        assert_eq!(mock.state.status_request_count(), 0);
        assert_eq!(mock.state.cert_request_count(), 0);
        drop(tls_local);

        let ts_connector = build_test_tls_connector(ts_chain.ca_der)?;
        let tls_ts = ts_connector
            .connect(
                ServerName::try_from("box.tailnet.ts.net")?,
                TcpStream::connect(addr).await?,
            )
            .await?;
        let peer_certs = tls_ts
            .get_ref()
            .1
            .peer_certificates()
            .ok_or("expected peer certificates")?;
        assert_eq!(peer_certs.len(), 2);
        assert_eq!(mock.state.cert_request_count(), 1);
        assert_eq!(tls_state.snapshot(true).tailscale_issue, None);
        drop(tls_ts);

        let unauth_chain = make_cert_chain(
            "unknown.tailnet.ts.net",
            now - TimeDuration::hours(1),
            now + TimeDuration::days(60),
        )?;
        let unauth_connector = build_test_tls_connector(unauth_chain.ca_der)?;
        let unauth_handshake = unauth_connector
            .connect(
                ServerName::try_from("unknown.tailnet.ts.net")?,
                TcpStream::connect(addr).await?,
            )
            .await;
        assert!(unauth_handshake.is_err());
        assert_eq!(tls_state.snapshot(true).tailscale_issue, None);

        shutdown.cancel();
        server_task.await?;
        mock.stop().await;
        Ok(())
    }
}
