// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::fs::{OpenOptions, TryLockError};
use std::future::Future;
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::process;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use beamshift_actor::lock_unpoison;
use beamshift_contracts::{
    ComponentKind, ComponentUpdateDecision, compare_component_hash, normalize_component_hash,
};
use beamshift_daemon_protocol::client::{DaemonClient, DaemonClientError, DaemonStopOutcome};
use beamshift_daemon_protocol::protocol::DaemonCapability;
use rustix::io::Errno;
use rustix::process::{Pid, test_kill_process};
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
    Unsupported,
}

#[derive(Debug)]
pub enum ComponentRolloutError {
    Daemon(DaemonClientError),
    DaemonExitTimedOut { pid: Option<u32> },
}

impl fmt::Display for ComponentRolloutError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Daemon(err) => write!(formatter, "terminal daemon rollout failed: {err}"),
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
            Self::DaemonExitTimedOut { .. } => None,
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
        if !self.daemon.supports(&DaemonCapability::GracefulStop) {
            return Ok(RolloutApplyOutcome::Unsupported);
        }
        let old_pid = self.daemon.daemon_pid();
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

fn is_external_pid_alive(pid: u32) -> bool {
    if pid == process::id() {
        return false;
    }
    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    let Some(pid) = Pid::from_raw(raw) else {
        return false;
    };
    !matches!(test_kill_process(pid), Err(Errno::SRCH))
}

fn is_daemon_lock_released(lock_path: &Path) -> bool {
    let file = match OpenOptions::new().write(true).open(lock_path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return true,
        Err(err) => {
            debug!(
                path = %lock_path.display(),
                %err,
                "failed to open terminal daemon lockfile while waiting for exit"
            );
            return false;
        }
    };
    match file.try_lock() {
        Ok(()) => {
            if let Err(err) = file.unlock() {
                debug!(
                    path = %lock_path.display(),
                    %err,
                    "failed to unlock probed terminal daemon lockfile"
                );
            }
            true
        }
        Err(TryLockError::WouldBlock) => false,
        Err(TryLockError::Error(err)) => {
            debug!(
                path = %lock_path.display(),
                %err,
                "failed to probe terminal daemon lockfile"
            );
            false
        }
    }
}

async fn wait_for_daemon_exit(
    daemon: &DaemonClient,
    old_pid: Option<u32>,
) -> Result<(), ComponentRolloutError> {
    let lock_path = daemon.run_dir().lock_path();
    let deadline = Instant::now() + DAEMON_EXIT_WAIT_LIMIT;
    loop {
        let ready = daemon.is_ready().await;
        match ready {
            Ok(true) => {
                if let (Some(previous), Some(current)) = (old_pid, daemon.daemon_pid())
                    && current != previous
                {
                    return Ok(());
                }
            }
            Ok(false) => {
                let pid_gone = old_pid.is_none_or(|pid| !is_external_pid_alive(pid));
                if pid_gone && is_daemon_lock_released(&lock_path) {
                    return Ok(());
                }
            }
            Err(err) if err.is_daemon_absent() => {
                let pid_gone = old_pid.is_none_or(|pid| !is_external_pid_alive(pid));
                if pid_gone && is_daemon_lock_released(&lock_path) {
                    return Ok(());
                }
            }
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
            let next_backoff = self.next_backoff_delay();
            tokio::select! {
                () = shutdown.cancelled() => break,
                () = self.notify.notified() => self.reconcile_all().await,
                _ = interval.tick() => self.reconcile_all().await,
                () = async {
                    match next_backoff {
                        Some(delay) => sleep(delay).await,
                        None => std::future::pending().await,
                    }
                } => self.reconcile_all().await,
            }
        }
    }

    fn next_backoff_delay(&self) -> Option<Duration> {
        let now = Instant::now();
        lock_unpoison(&self.states)
            .values()
            .filter_map(|entry| entry.next_retry_at)
            .min()
            .map(|retry_at| retry_at.saturating_duration_since(now))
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
        let Some(previous_status) = self.begin_attempt(&component, &running, &target) else {
            return;
        };
        let outcome = backend.apply_update().await;
        self.finish_attempt(
            backend,
            component,
            running,
            target,
            &previous_status,
            outcome,
        );
    }

    fn begin_attempt(
        &self,
        component: &str,
        running: &str,
        target: &str,
    ) -> Option<ComponentRolloutState> {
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
                    running_hash: Some(running.to_owned()),
                    target_hash: target.to_owned(),
                    attempts: entry.attempts_for_target,
                    exhausted: true,
                },
            };
            return None;
        }
        if entry.next_retry_at.is_some_and(|retry_at| now < retry_at) {
            entry.report = ComponentRolloutReport {
                component: component.to_owned(),
                target_hash: Some(target.to_owned()),
                running_hash: Some(running.to_owned()),
                status: ComponentRolloutState::BackedOff {
                    running_hash: Some(running.to_owned()),
                    target_hash: target.to_owned(),
                    attempts: entry.attempts_for_target,
                    exhausted: false,
                },
            };
            return None;
        }
        let previous_status = entry.report.status.clone();
        if !matches!(
            previous_status,
            ComponentRolloutState::Deferred { .. } | ComponentRolloutState::Unsupported { .. }
        ) {
            entry.report = ComponentRolloutReport {
                component: component.to_owned(),
                target_hash: Some(target.to_owned()),
                running_hash: Some(running.to_owned()),
                status: ComponentRolloutState::Applying {
                    running_hash: running.to_owned(),
                    target_hash: target.to_owned(),
                },
            };
        }
        Some(previous_status)
    }

    fn finish_attempt(
        &self,
        backend: &dyn ComponentRolloutBackend,
        component: String,
        running: String,
        target: String,
        previous_status: &ComponentRolloutState,
        outcome: Result<RolloutApplyOutcome, ComponentRolloutError>,
    ) {
        match outcome {
            Ok(RolloutApplyOutcome::Unsupported) => {
                self.record_unsupported(component, running, target, previous_status);
            }
            Ok(RolloutApplyOutcome::Deferred { active_sessions }) => {
                self.record_deferred(component, running, target, active_sessions, previous_status);
            }
            Ok(RolloutApplyOutcome::Replaced) => {
                self.record_replaced(backend, &component, &running, target);
            }
            Err(err) => {
                let (attempts, exhausted, backoff) =
                    self.record_failure(&component, Some(running.clone()), target.clone());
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

    fn record_unsupported(
        &self,
        component: String,
        running: String,
        target: String,
        previous_status: &ComponentRolloutState,
    ) {
        let newly_unsupported = !matches!(
            previous_status,
            ComponentRolloutState::Unsupported {
                running_hash: prev_running,
                target_hash: prev_target,
            } if prev_running == &running && prev_target == &target
        );
        if newly_unsupported {
            info!(
                component = %component,
                running_hash = %running,
                target_hash = %target,
                "skipping rolling component update because running daemon lacks graceful stop support"
            );
        }
        let mut states = lock_unpoison(&self.states);
        let entry = states
            .entry(component.clone())
            .or_insert_with(|| RolloutAttemptState::new(&component));
        entry.report = ComponentRolloutReport {
            component,
            target_hash: Some(target.clone()),
            running_hash: Some(running.clone()),
            status: ComponentRolloutState::Unsupported {
                running_hash: running,
                target_hash: target,
            },
        };
    }

    fn record_deferred(
        &self,
        component: String,
        running: String,
        target: String,
        active_sessions: usize,
        previous_status: &ComponentRolloutState,
    ) {
        let newly_deferred = !matches!(
            previous_status,
            ComponentRolloutState::Deferred {
                running_hash: prev_running,
                target_hash: prev_target,
                active_sessions: prev_sessions,
            } if prev_running == &running
                && prev_target == &target
                && *prev_sessions == active_sessions
        );
        if newly_deferred {
            info!(
                component = %component,
                running_hash = %running,
                target_hash = %target,
                active_sessions,
                "deferring component rollout until active terminal sessions close"
            );
        }
        let mut states = lock_unpoison(&self.states);
        let entry = states
            .entry(component.clone())
            .or_insert_with(|| RolloutAttemptState::new(&component));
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

    fn record_replaced(
        &self,
        backend: &dyn ComponentRolloutBackend,
        component: &str,
        running: &str,
        target: String,
    ) {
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
            self.record_up_to_date(component, post_hash, Some(target));
        } else {
            let (attempts, exhausted, backoff) =
                self.record_failure(component, post_hash.clone(), target.clone());
            warn!(
                component = %component,
                observed_hash = post_hash.as_deref().unwrap_or("none"),
                target_hash = %target,
                attempts,
                exhausted,
                retry_after_ms = backoff.as_millis(),
                "component restarted but still reports mismatched build hash; backing off"
            );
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
        running_hash: Option<String>,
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
            running_hash: running_hash.clone(),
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
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use beamshift_actor::lock_unpoison;
    use beamshift_contracts::ComponentKind;
    use tokio::time::{sleep, timeout};
    use tokio_util::sync::CancellationToken;

    use super::{
        ComponentDescriptor, ComponentRolloutBackend, ComponentRolloutCoordinator,
        RolloutApplyFuture, RolloutApplyOutcome,
    };
    use crate::control::{ComponentRolloutReport, ComponentRolloutState};

    fn coordinator_with_policy(
        backends: Vec<Arc<dyn ComponentRolloutBackend>>,
        max_attempts_per_target: u32,
        base_backoff: Duration,
        max_backoff: Duration,
    ) -> ComponentRolloutCoordinator {
        let mut coordinator = ComponentRolloutCoordinator::new(backends);
        coordinator.max_attempts_per_target = max_attempts_per_target;
        coordinator.base_backoff = base_backoff;
        coordinator.max_backoff = max_backoff;
        coordinator
    }

    async fn reconcile_and_report(
        coordinator: &ComponentRolloutCoordinator,
    ) -> Vec<ComponentRolloutReport> {
        coordinator.reconcile_all().await;
        coordinator.reports()
    }

    struct MockDaemonBackend {
        target_hash: StdMutex<String>,
        running_hash: StdMutex<Option<String>>,
        active_sessions: AtomicUsize,
        unsupported: AtomicBool,
        next_hash_after_replace: StdMutex<Option<String>>,
        apply_calls: StdMutex<usize>,
    }

    impl MockDaemonBackend {
        fn new(running: Option<&str>, target: &str, active_sessions: usize) -> Self {
            Self {
                target_hash: StdMutex::new(target.to_owned()),
                running_hash: StdMutex::new(running.map(ToOwned::to_owned)),
                active_sessions: AtomicUsize::new(active_sessions),
                unsupported: AtomicBool::new(false),
                next_hash_after_replace: StdMutex::new(Some(target.to_owned())),
                apply_calls: StdMutex::new(0),
            }
        }

        fn set_active_sessions(&self, count: usize) {
            self.active_sessions.store(count, Ordering::SeqCst);
        }

        fn set_unsupported(&self, unsupported: bool) {
            self.unsupported.store(unsupported, Ordering::SeqCst);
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
                if self.unsupported.load(Ordering::SeqCst) {
                    return Ok(RolloutApplyOutcome::Unsupported);
                }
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
        let backend = Arc::new(MockDaemonBackend::new(Some(" hash-v1 "), "hash-v1", 0));
        let coordinator = ComponentRolloutCoordinator::new(vec![
            Arc::clone(&backend) as Arc<dyn ComponentRolloutBackend>
        ]);

        let reports = reconcile_and_report(&coordinator).await;
        assert_eq!(backend.apply_calls(), 0);
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].status, ComponentRolloutState::UpToDate);
        assert_eq!(reports[0].running_hash.as_deref(), Some("hash-v1"));
        assert_eq!(reports[0].target_hash.as_deref(), Some("hash-v1"));

        let second_reports = reconcile_and_report(&coordinator).await;
        assert_eq!(backend.apply_calls(), 0);
        assert_eq!(second_reports[0].status, ComponentRolloutState::UpToDate);
    }

    #[tokio::test]
    async fn update_defers_while_active_ptys_exist_then_replaces_when_idle() {
        let backend = Arc::new(MockDaemonBackend::new(Some("hash-v1"), "hash-v2", 2));
        let coordinator = ComponentRolloutCoordinator::new(vec![
            Arc::clone(&backend) as Arc<dyn ComponentRolloutBackend>
        ]);

        let deferred = reconcile_and_report(&coordinator).await;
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
        let still_deferred = reconcile_and_report(&coordinator).await;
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
        let replaced = reconcile_and_report(&coordinator).await;
        assert_eq!(backend.apply_calls(), 3);
        assert_eq!(replaced[0].status, ComponentRolloutState::UpToDate);
        assert_eq!(backend.running_hash().as_deref(), Some("hash-v2"));
    }

    #[tokio::test]
    async fn legacy_daemon_without_graceful_stop_reports_unsupported() {
        let backend = Arc::new(MockDaemonBackend::new(Some("hash-v1"), "hash-v2", 0));
        backend.set_unsupported(true);
        let coordinator = ComponentRolloutCoordinator::new(vec![
            Arc::clone(&backend) as Arc<dyn ComponentRolloutBackend>
        ]);

        let first = reconcile_and_report(&coordinator).await;
        assert_eq!(
            first[0].status,
            ComponentRolloutState::Unsupported {
                running_hash: String::from("hash-v1"),
                target_hash: String::from("hash-v2"),
            }
        );
        assert_eq!(backend.running_hash().as_deref(), Some("hash-v1"));
    }

    #[tokio::test]
    async fn replaced_daemon_reporting_missing_hash_publishes_none_instead_of_old_hash() {
        let backend = Arc::new(MockDaemonBackend::new(Some("hash-old"), "hash-new", 0));
        backend.set_next_hash_after_replace(None);
        let coordinator = coordinator_with_policy(
            vec![Arc::clone(&backend) as Arc<dyn ComponentRolloutBackend>],
            2,
            Duration::ZERO,
            Duration::ZERO,
        );

        let report = reconcile_and_report(&coordinator).await;
        assert_eq!(report[0].running_hash, None);
        assert_eq!(
            report[0].status,
            ComponentRolloutState::BackedOff {
                running_hash: None,
                target_hash: String::from("hash-new"),
                attempts: 1,
                exhausted: false,
            }
        );
    }

    #[tokio::test]
    async fn loop_guard_caps_retries_when_replaced_binary_keeps_old_hash() {
        let backend = Arc::new(MockDaemonBackend::new(Some("hash-old"), "hash-new", 0));
        backend.set_next_hash_after_replace(Some("hash-old"));
        let coordinator = coordinator_with_policy(
            vec![Arc::clone(&backend) as Arc<dyn ComponentRolloutBackend>],
            2,
            Duration::ZERO,
            Duration::ZERO,
        );

        let first = reconcile_and_report(&coordinator).await;
        assert_eq!(backend.apply_calls(), 1);
        assert_eq!(
            first[0].status,
            ComponentRolloutState::BackedOff {
                running_hash: Some(String::from("hash-old")),
                target_hash: String::from("hash-new"),
                attempts: 1,
                exhausted: false,
            }
        );

        let second = reconcile_and_report(&coordinator).await;
        assert_eq!(backend.apply_calls(), 2);
        assert_eq!(
            second[0].status,
            ComponentRolloutState::BackedOff {
                running_hash: Some(String::from("hash-old")),
                target_hash: String::from("hash-new"),
                attempts: 2,
                exhausted: true,
            }
        );

        let third = reconcile_and_report(&coordinator).await;
        assert_eq!(backend.apply_calls(), 2);
        assert_eq!(
            third[0].status,
            ComponentRolloutState::BackedOff {
                running_hash: Some(String::from("hash-old")),
                target_hash: String::from("hash-new"),
                attempts: 2,
                exhausted: true,
            }
        );
    }

    #[tokio::test]
    async fn backoff_window_prevents_immediate_spin_and_loop_wakes_promptly_after_expiry() {
        let backend = Arc::new(MockDaemonBackend::new(Some("hash-old"), "hash-new", 0));
        backend.set_next_hash_after_replace(Some("hash-old"));
        let coordinator = Arc::new(coordinator_with_policy(
            vec![Arc::clone(&backend) as Arc<dyn ComponentRolloutBackend>],
            2,
            Duration::from_millis(80),
            Duration::from_millis(80),
        ));

        let shutdown = CancellationToken::new();
        let handle = coordinator.spawn(shutdown.clone());

        let reached_second = timeout(Duration::from_secs(2), async {
            while backend.apply_calls() < 2 {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        shutdown.cancel();
        assert!(handle.await.is_ok());
        assert!(
            reached_second.is_ok(),
            "backoff timer should trigger retry promptly without waiting 30s"
        );
    }
}
