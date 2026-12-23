// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::process;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use beamshift_actor::lock_unpoison;
use beamshift_contracts::{
    ComponentKind, ComponentUpdateDecision, compare_component_hash, normalize_component_hash,
};
use beamshift_core::terminal::TabState;
use beamshift_daemon_protocol::client::{DaemonClient, DaemonClientError, DaemonStopOutcome};
use beamshift_daemon_protocol::protocol::DaemonCapability;
use rustix::process::{Pid, Signal, kill_process};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::task;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::control::{ComponentRolloutReport, ComponentRolloutState};

const DEFAULT_MAX_ATTEMPTS_PER_TARGET: u32 = 3;
const DEFAULT_BASE_BACKOFF: Duration = Duration::from_secs(5);
const DEFAULT_MAX_BACKOFF: Duration = Duration::from_secs(60);
const PERIODIC_CHECK_INTERVAL: Duration = Duration::from_secs(30);
const DAEMON_EXIT_POLL_INTERVAL: Duration = Duration::from_millis(50);
const DAEMON_EXIT_WAIT_LIMIT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentDescriptor {
    pub name: String,
    pub target_hash: Option<String>,
}

impl ComponentDescriptor {
    #[must_use]
    pub fn known(kind: ComponentKind, target_hash: impl Into<String>) -> Self {
        Self::custom(kind.as_str(), target_hash)
    }

    #[must_use]
    pub fn custom(name: impl Into<String>, target_hash: impl Into<String>) -> Self {
        let raw = target_hash.into();
        let normalized = normalize_component_hash(Some(&raw)).map(ToOwned::to_owned);
        Self {
            name: name.into(),
            target_hash: normalized,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RolloutApplyOutcome {
    Replaced,
    Deferred { active_sessions: usize },
}

#[derive(Debug)]
pub enum ComponentRolloutError {
    Daemon(DaemonClientError),
    MissingDaemonPid,
    InvalidDaemonPid { pid: u32 },
    SignalDaemon { pid: u32, source: io::Error },
    DaemonExitTimedOut { pid: Option<u32> },
}

impl fmt::Display for ComponentRolloutError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Daemon(err) => write!(formatter, "terminal daemon rollout failed: {err}"),
            Self::MissingDaemonPid => {
                formatter.write_str("running terminal daemon PID is unknown for legacy stop")
            }
            Self::InvalidDaemonPid { pid } => {
                write!(formatter, "invalid terminal daemon PID {pid}")
            }
            Self::SignalDaemon { pid, .. } => {
                write!(formatter, "failed to signal terminal daemon pid {pid}")
            }
            Self::DaemonExitTimedOut { pid } => match pid {
                Some(pid) => write!(
                    formatter,
                    "terminal daemon pid {pid} did not exit after graceful stop request"
                ),
                None => {
                    formatter.write_str("terminal daemon did not exit after graceful stop request")
                }
            },
        }
    }
}

impl Error for ComponentRolloutError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Daemon(source) => Some(source),
            Self::SignalDaemon { source, .. } => Some(source),
            Self::MissingDaemonPid
            | Self::InvalidDaemonPid { .. }
            | Self::DaemonExitTimedOut { .. } => None,
        }
    }
}

pub type RolloutApplyFuture<'a> =
    Pin<Box<dyn Future<Output = Result<RolloutApplyOutcome, ComponentRolloutError>> + Send + 'a>>;

pub trait ComponentRolloutBackend: Send + Sync {
    fn descriptor(&self) -> ComponentDescriptor;
    fn running_hash(&self) -> Option<String>;
    fn apply_update(&self) -> RolloutApplyFuture<'_>;
}

pub struct DaemonRolloutBackend {
    daemon: Arc<DaemonClient>,
    target_hash: String,
}

impl DaemonRolloutBackend {
    #[must_use]
    pub fn new(daemon: Arc<DaemonClient>, target_hash: impl Into<String>) -> Self {
        Self {
            daemon,
            target_hash: target_hash.into(),
        }
    }

    async fn replace_idle_daemon(&self) -> Result<RolloutApplyOutcome, ComponentRolloutError> {
        let old_pid = self.daemon.daemon_pid();
        if self.daemon.supports(&DaemonCapability::GracefulStop) {
            match self
                .daemon
                .stop_if_idle()
                .await
                .map_err(ComponentRolloutError::Daemon)?
            {
                DaemonStopOutcome::Busy { active_sessions } => {
                    return Ok(RolloutApplyOutcome::Deferred { active_sessions });
                }
                DaemonStopOutcome::Stopped => {}
            }
        } else {
            let tabs = self
                .daemon
                .list_tabs(None)
                .await
                .map_err(ComponentRolloutError::Daemon)?;
            let active_sessions = tabs
                .iter()
                .filter(|tab| !matches!(tab.state, TabState::Exited { .. }))
                .count();
            if active_sessions > 0 {
                return Ok(RolloutApplyOutcome::Deferred { active_sessions });
            }
            let pid_u32 = old_pid.ok_or(ComponentRolloutError::MissingDaemonPid)?;
            if pid_u32 == process::id() {
                return Err(ComponentRolloutError::InvalidDaemonPid { pid: pid_u32 });
            }
            let raw_pid = i32::try_from(pid_u32)
                .ok()
                .and_then(Pid::from_raw)
                .ok_or(ComponentRolloutError::InvalidDaemonPid { pid: pid_u32 })?;
            match kill_process(raw_pid, Signal::TERM) {
                Ok(()) | Err(rustix::io::Errno::SRCH) => {}
                Err(err) => {
                    return Err(ComponentRolloutError::SignalDaemon {
                        pid: pid_u32,
                        source: io::Error::from(err),
                    });
                }
            }
        }

        wait_for_daemon_exit(&self.daemon, old_pid).await?;
        self.daemon
            .ensure_running()
            .await
            .map_err(ComponentRolloutError::Daemon)?;
        Ok(RolloutApplyOutcome::Replaced)
    }
}

impl ComponentRolloutBackend for DaemonRolloutBackend {
    fn descriptor(&self) -> ComponentDescriptor {
        ComponentDescriptor::known(ComponentKind::Daemon, self.target_hash.clone())
    }

    fn running_hash(&self) -> Option<String> {
        self.daemon.daemon_build_hash()
    }

    fn apply_update(&self) -> RolloutApplyFuture<'_> {
        Box::pin(async move { self.replace_idle_daemon().await })
    }
}

async fn wait_for_daemon_exit(
    daemon: &DaemonClient,
    old_pid: Option<u32>,
) -> Result<(), ComponentRolloutError> {
    let deadline = Instant::now() + DAEMON_EXIT_WAIT_LIMIT;
    loop {
        match daemon.is_ready().await {
            Ok(false) => return Ok(()),
            Ok(true) => {
                if let (Some(previous), Some(current)) = (old_pid, daemon.daemon_pid())
                    && current != previous
                {
                    return Ok(());
                }
            }
            Err(err) if err.is_daemon_absent() => return Ok(()),
            Err(err) => {
                debug!(%err, "transient error while waiting for old terminal daemon exit");
            }
        }
        if Instant::now() >= deadline {
            return Err(ComponentRolloutError::DaemonExitTimedOut { pid: old_pid });
        }
        sleep(DAEMON_EXIT_POLL_INTERVAL).await;
    }
}

#[derive(Debug, Clone)]
struct RolloutAttemptState {
    last_target_hash: Option<String>,
    attempts_for_target: u32,
    next_retry_at: Option<Instant>,
    report: ComponentRolloutReport,
}

impl RolloutAttemptState {
    fn new(component: &str) -> Self {
        Self {
            last_target_hash: None,
            attempts_for_target: 0,
            next_retry_at: None,
            report: ComponentRolloutReport {
                component: component.to_owned(),
                target_hash: None,
                running_hash: None,
                status: ComponentRolloutState::MissingHash,
            },
        }
    }

    fn reset_for_target(&mut self, target_hash: &str) {
        if self.last_target_hash.as_deref() != Some(target_hash) {
            self.last_target_hash = Some(target_hash.to_owned());
            self.attempts_for_target = 0;
            self.next_retry_at = None;
        }
    }
}

pub struct ComponentRolloutCoordinator {
    backends: StdMutex<Vec<Arc<dyn ComponentRolloutBackend>>>,
    states: StdMutex<BTreeMap<String, RolloutAttemptState>>,
    reconcile_lock: AsyncMutex<()>,
    notify: Notify,
    max_attempts_per_target: u32,
    base_backoff: Duration,
    max_backoff: Duration,
}

impl ComponentRolloutCoordinator {
    #[must_use]
    pub fn new(backends: Vec<Arc<dyn ComponentRolloutBackend>>) -> Self {
        let mut states = BTreeMap::new();
        for backend in &backends {
            let desc = backend.descriptor();
            drop(states.insert(desc.name.clone(), RolloutAttemptState::new(&desc.name)));
        }
        Self {
            backends: StdMutex::new(backends),
            states: StdMutex::new(states),
            reconcile_lock: AsyncMutex::new(()),
            notify: Notify::new(),
            max_attempts_per_target: DEFAULT_MAX_ATTEMPTS_PER_TARGET,
            base_backoff: DEFAULT_BASE_BACKOFF,
            max_backoff: DEFAULT_MAX_BACKOFF,
        }
    }

    #[must_use]
    pub const fn with_retry_policy(
        mut self,
        max_attempts_per_target: u32,
        base_backoff: Duration,
        max_backoff: Duration,
    ) -> Self {
        self.max_attempts_per_target = max_attempts_per_target;
        self.base_backoff = base_backoff;
        self.max_backoff = max_backoff;
        self
    }

    pub fn register(&self, backend: Arc<dyn ComponentRolloutBackend>) {
        let name = backend.descriptor().name;
        lock_unpoison(&self.backends).push(backend);
        let mut states = lock_unpoison(&self.states);
        if !states.contains_key(&name) {
            drop(states.insert(name.clone(), RolloutAttemptState::new(&name)));
        }
        drop(states);
        self.notify_check();
    }

    pub fn notify_check(&self) {
        self.notify.notify_one();
    }

    #[must_use]
    pub fn reports(&self) -> Vec<ComponentRolloutReport> {
        lock_unpoison(&self.states)
            .values()
            .map(|entry| entry.report.clone())
            .collect()
    }

    pub async fn reconcile_once(&self) -> Vec<ComponentRolloutReport> {
        self.reconcile_all().await;
        self.reports()
    }

    #[must_use]
    pub fn spawn(self: &Arc<Self>, shutdown: CancellationToken) -> task::JoinHandle<()> {
        let coordinator = Arc::clone(self);
        tokio::spawn(async move {
            coordinator.run_loop(shutdown).await;
        })
    }

    async fn run_loop(&self, shutdown: CancellationToken) {
        self.reconcile_all().await;
        let start = tokio::time::Instant::now() + PERIODIC_CHECK_INTERVAL;
        let mut interval = tokio::time::interval_at(start, PERIODIC_CHECK_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = shutdown.cancelled() => break,
                () = self.notify.notified() => self.reconcile_all().await,
                _ = interval.tick() => self.reconcile_all().await,
            }
        }
    }

    async fn reconcile_all(&self) {
        let guard = self.reconcile_lock.lock().await;
        let snapshot: Vec<Arc<dyn ComponentRolloutBackend>> = lock_unpoison(&self.backends).clone();
        for backend in snapshot {
            self.reconcile_backend(backend.as_ref()).await;
        }
        drop(guard);
    }

    async fn reconcile_backend(&self, backend: &dyn ComponentRolloutBackend) {
        let descriptor = backend.descriptor();
        let component = descriptor.name;
        let target_hash = descriptor.target_hash;
        let running_hash = backend
            .running_hash()
            .and_then(|hash| normalize_component_hash(Some(&hash)).map(ToOwned::to_owned));

        match compare_component_hash(running_hash.as_deref(), target_hash.as_deref()) {
            ComponentUpdateDecision::Unchanged => {
                self.record_up_to_date(&component, running_hash, target_hash);
                return;
            }
            ComponentUpdateDecision::Missing => {
                self.record_missing(&component, running_hash, target_hash);
                return;
            }
            ComponentUpdateDecision::UpdateRequired => {}
        }

        let (Some(running), Some(target)) = (running_hash, target_hash) else {
            return;
        };
        if !self.begin_attempt(&component, &running, &target) {
            return;
        }
        let outcome = backend.apply_update().await;
        self.finish_attempt(backend, component, running, target, outcome);
    }

    fn begin_attempt(&self, component: &str, running: &str, target: &str) -> bool {
        let now = Instant::now();
        let mut states = lock_unpoison(&self.states);
        let entry = states
            .entry(component.to_owned())
            .or_insert_with(|| RolloutAttemptState::new(component));
        entry.reset_for_target(target);
        if entry.attempts_for_target >= self.max_attempts_per_target {
            entry.report = ComponentRolloutReport {
                component: component.to_owned(),
                target_hash: Some(target.to_owned()),
                running_hash: Some(running.to_owned()),
                status: ComponentRolloutState::BackedOff {
                    running_hash: running.to_owned(),
                    target_hash: target.to_owned(),
                    attempts: entry.attempts_for_target,
                    exhausted: true,
                },
            };
            return false;
        }
        if entry.next_retry_at.is_some_and(|retry_at| now < retry_at) {
            entry.report = ComponentRolloutReport {
                component: component.to_owned(),
                target_hash: Some(target.to_owned()),
                running_hash: Some(running.to_owned()),
                status: ComponentRolloutState::BackedOff {
                    running_hash: running.to_owned(),
                    target_hash: target.to_owned(),
                    attempts: entry.attempts_for_target,
                    exhausted: false,
                },
            };
            return false;
        }
        entry.report = ComponentRolloutReport {
            component: component.to_owned(),
            target_hash: Some(target.to_owned()),
            running_hash: Some(running.to_owned()),
            status: ComponentRolloutState::Applying {
                running_hash: running.to_owned(),
                target_hash: target.to_owned(),
            },
        };
        true
    }

    fn finish_attempt(
        &self,
        backend: &dyn ComponentRolloutBackend,
        component: String,
        running: String,
        target: String,
        outcome: Result<RolloutApplyOutcome, ComponentRolloutError>,
    ) {
        match outcome {
            Ok(RolloutApplyOutcome::Deferred { active_sessions }) => {
                let mut states = lock_unpoison(&self.states);
                let entry = states
                    .entry(component.clone())
                    .or_insert_with(|| RolloutAttemptState::new(&component));
                let newly_deferred = !matches!(
                    entry.report.status,
                    ComponentRolloutState::Deferred {
                        active_sessions: prev,
                        ..
                    } if prev == active_sessions
                );
                if newly_deferred {
                    info!(
                        component = %component,
                        running_hash = %running,
                        target_hash = %target,
                        active_sessions,
                        "deferring component rollout until active terminal sessions exit"
                    );
                }
                entry.report = ComponentRolloutReport {
                    component,
                    target_hash: Some(target.clone()),
                    running_hash: Some(running.clone()),
                    status: ComponentRolloutState::Deferred {
                        running_hash: running,
                        target_hash: target,
                        active_sessions,
                    },
                };
            }
            Ok(RolloutApplyOutcome::Replaced) => {
                let post_hash = backend
                    .running_hash()
                    .and_then(|hash| normalize_component_hash(Some(&hash)).map(ToOwned::to_owned));
                if compare_component_hash(post_hash.as_deref(), Some(&target))
                    == ComponentUpdateDecision::Unchanged
                {
                    info!(
                        component = %component,
                        previous_hash = %running,
                        target_hash = %target,
                        "rolling component update completed"
                    );
                    self.record_up_to_date(&component, post_hash, Some(target));
                } else {
                    let observed = post_hash.unwrap_or_else(|| running.clone());
                    let (attempts, exhausted, backoff) =
                        self.record_failure(&component, observed.clone(), target.clone());
                    warn!(
                        component = %component,
                        observed_hash = %observed,
                        target_hash = %target,
                        attempts,
                        exhausted,
                        retry_after_ms = backoff.as_millis(),
                        "component restarted but still reports mismatched build hash; backing off"
                    );
                }
            }
            Err(err) => {
                let (attempts, exhausted, backoff) =
                    self.record_failure(&component, running.clone(), target.clone());
                warn!(
                    component = %component,
                    running_hash = %running,
                    target_hash = %target,
                    attempts,
                    exhausted,
                    retry_after_ms = backoff.as_millis(),
                    error = &err as &dyn Error,
                    "component rollout attempt failed"
                );
            }
        }
    }

    fn record_up_to_date(
        &self,
        component: &str,
        running_hash: Option<String>,
        target_hash: Option<String>,
    ) {
        let mut states = lock_unpoison(&self.states);
        let entry = states
            .entry(component.to_owned())
            .or_insert_with(|| RolloutAttemptState::new(component));
        entry.attempts_for_target = 0;
        entry.next_retry_at = None;
        entry.last_target_hash.clone_from(&target_hash);
        entry.report = ComponentRolloutReport {
            component: component.to_owned(),
            target_hash,
            running_hash,
            status: ComponentRolloutState::UpToDate,
        };
    }

    fn record_missing(
        &self,
        component: &str,
        running_hash: Option<String>,
        target_hash: Option<String>,
    ) {
        let mut states = lock_unpoison(&self.states);
        let entry = states
            .entry(component.to_owned())
            .or_insert_with(|| RolloutAttemptState::new(component));
        entry.report = ComponentRolloutReport {
            component: component.to_owned(),
            target_hash,
            running_hash,
            status: ComponentRolloutState::MissingHash,
        };
    }

    fn record_failure(
        &self,
        component: &str,
        running_hash: String,
        target_hash: String,
    ) -> (u32, bool, Duration) {
        let mut states = lock_unpoison(&self.states);
        let entry = states
            .entry(component.to_owned())
            .or_insert_with(|| RolloutAttemptState::new(component));
        entry.reset_for_target(&target_hash);
        entry.attempts_for_target = entry.attempts_for_target.saturating_add(1);
        let attempts = entry.attempts_for_target;
        let exhausted = attempts >= self.max_attempts_per_target;
        let multiplier = 1_u32
            .checked_shl(attempts.saturating_sub(1))
            .unwrap_or(u32::MAX);
        let backoff = self
            .base_backoff
            .saturating_mul(multiplier)
            .min(self.max_backoff);
        entry.next_retry_at = if exhausted {
            None
        } else {
            Some(Instant::now() + backoff)
        };
        entry.report = ComponentRolloutReport {
            component: component.to_owned(),
            target_hash: Some(target_hash.clone()),
            running_hash: Some(running_hash.clone()),
            status: ComponentRolloutState::BackedOff {
                running_hash,
                target_hash,
                attempts,
                exhausted,
            },
        };
        (attempts, exhausted, backoff)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use beamshift_actor::lock_unpoison;
    use beamshift_contracts::ComponentKind;

    use super::{
        ComponentDescriptor, ComponentRolloutBackend, ComponentRolloutCoordinator,
        RolloutApplyFuture, RolloutApplyOutcome,
    };
    use crate::control::ComponentRolloutState;

    struct MockDaemonBackend {
        target_hash: StdMutex<String>,
        running_hash: StdMutex<Option<String>>,
        active_sessions: AtomicUsize,
        next_hash_after_replace: StdMutex<Option<String>>,
        apply_calls: StdMutex<usize>,
    }

    impl MockDaemonBackend {
        fn new(running: Option<&str>, target: &str, active_sessions: usize) -> Self {
            Self {
                target_hash: StdMutex::new(target.to_owned()),
                running_hash: StdMutex::new(running.map(ToOwned::to_owned)),
                active_sessions: AtomicUsize::new(active_sessions),
                next_hash_after_replace: StdMutex::new(Some(target.to_owned())),
                apply_calls: StdMutex::new(0),
            }
        }

        fn set_active_sessions(&self, count: usize) {
            self.active_sessions.store(count, Ordering::SeqCst);
        }

        fn set_next_hash_after_replace(&self, hash: Option<&str>) {
            *lock_unpoison(&self.next_hash_after_replace) = hash.map(ToOwned::to_owned);
        }

        fn apply_calls(&self) -> usize {
            *lock_unpoison(&self.apply_calls)
        }
    }

    impl ComponentRolloutBackend for MockDaemonBackend {
        fn descriptor(&self) -> ComponentDescriptor {
            let target = lock_unpoison(&self.target_hash).clone();
            ComponentDescriptor::known(ComponentKind::Daemon, target)
        }

        fn running_hash(&self) -> Option<String> {
            lock_unpoison(&self.running_hash).clone()
        }

        fn apply_update(&self) -> RolloutApplyFuture<'_> {
            Box::pin(async move {
                *lock_unpoison(&self.apply_calls) += 1;
                let active = self.active_sessions.load(Ordering::SeqCst);
                if active > 0 {
                    return Ok(RolloutApplyOutcome::Deferred {
                        active_sessions: active,
                    });
                }
                let next = lock_unpoison(&self.next_hash_after_replace).clone();
                *lock_unpoison(&self.running_hash) = next;
                Ok(RolloutApplyOutcome::Replaced)
            })
        }
    }

    #[tokio::test]
    async fn unchanged_hash_never_triggers_daemon_restart() {
        let backend = Arc::new(MockDaemonBackend::new(Some("hash-v1"), "hash-v1", 0));
        let coordinator = ComponentRolloutCoordinator::new(vec![
            Arc::clone(&backend) as Arc<dyn ComponentRolloutBackend>
        ]);

        let reports = coordinator.reconcile_once().await;
        assert_eq!(backend.apply_calls(), 0);
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].status, ComponentRolloutState::UpToDate);
    }

    #[tokio::test]
    async fn update_defers_while_active_ptys_exist_then_replaces_when_idle() {
        let backend = Arc::new(MockDaemonBackend::new(Some("hash-v1"), "hash-v2", 2));
        let coordinator = ComponentRolloutCoordinator::new(vec![
            Arc::clone(&backend) as Arc<dyn ComponentRolloutBackend>
        ]);

        let deferred = coordinator.reconcile_once().await;
        assert_eq!(backend.apply_calls(), 1);
        assert_eq!(
            deferred[0].status,
            ComponentRolloutState::Deferred {
                running_hash: String::from("hash-v1"),
                target_hash: String::from("hash-v2"),
                active_sessions: 2,
            }
        );

        backend.set_active_sessions(1);
        let still_deferred = coordinator.reconcile_once().await;
        assert_eq!(backend.apply_calls(), 2);
        assert_eq!(
            still_deferred[0].status,
            ComponentRolloutState::Deferred {
                running_hash: String::from("hash-v1"),
                target_hash: String::from("hash-v2"),
                active_sessions: 1,
            }
        );

        backend.set_active_sessions(0);
        let replaced = coordinator.reconcile_once().await;
        assert_eq!(backend.apply_calls(), 3);
        assert_eq!(replaced[0].status, ComponentRolloutState::UpToDate);
        assert_eq!(backend.running_hash().as_deref(), Some("hash-v2"));
    }

    #[tokio::test]
    async fn loop_guard_caps_retries_when_replaced_binary_keeps_old_hash() {
        let backend = Arc::new(MockDaemonBackend::new(Some("hash-old"), "hash-new", 0));
        backend.set_next_hash_after_replace(Some("hash-old"));
        let coordinator = ComponentRolloutCoordinator::new(vec![
            Arc::clone(&backend) as Arc<dyn ComponentRolloutBackend>
        ])
        .with_retry_policy(2, Duration::ZERO, Duration::ZERO);

        let first = coordinator.reconcile_once().await;
        assert_eq!(backend.apply_calls(), 1);
        assert_eq!(
            first[0].status,
            ComponentRolloutState::BackedOff {
                running_hash: String::from("hash-old"),
                target_hash: String::from("hash-new"),
                attempts: 1,
                exhausted: false,
            }
        );

        let second = coordinator.reconcile_once().await;
        assert_eq!(backend.apply_calls(), 2);
        assert_eq!(
            second[0].status,
            ComponentRolloutState::BackedOff {
                running_hash: String::from("hash-old"),
                target_hash: String::from("hash-new"),
                attempts: 2,
                exhausted: true,
            }
        );

        let third = coordinator.reconcile_once().await;
        assert_eq!(backend.apply_calls(), 2);
        assert_eq!(
            third[0].status,
            ComponentRolloutState::BackedOff {
                running_hash: String::from("hash-old"),
                target_hash: String::from("hash-new"),
                attempts: 2,
                exhausted: true,
            }
        );
    }

    #[tokio::test]
    async fn backoff_window_prevents_immediate_spin_before_exhaustion() {
        let backend = Arc::new(MockDaemonBackend::new(Some("hash-old"), "hash-new", 0));
        backend.set_next_hash_after_replace(Some("hash-old"));
        let coordinator = ComponentRolloutCoordinator::new(vec![
            Arc::clone(&backend) as Arc<dyn ComponentRolloutBackend>
        ])
        .with_retry_policy(3, Duration::from_secs(60), Duration::from_secs(60));

        let first = coordinator.reconcile_once().await;
        assert_eq!(backend.apply_calls(), 1);
        assert_eq!(
            first[0].status,
            ComponentRolloutState::BackedOff {
                running_hash: String::from("hash-old"),
                target_hash: String::from("hash-new"),
                attempts: 1,
                exhausted: false,
            }
        );

        let immediate_retry = coordinator.reconcile_once().await;
        assert_eq!(backend.apply_calls(), 1);
        assert_eq!(
            immediate_retry[0].status,
            ComponentRolloutState::BackedOff {
                running_hash: String::from("hash-old"),
                target_hash: String::from("hash-new"),
                attempts: 1,
                exhausted: false,
            }
        );
    }
}
