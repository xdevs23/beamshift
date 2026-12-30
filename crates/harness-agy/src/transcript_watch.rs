// SPDX-License-Identifier: AGPL-3.0-only

#[cfg(target_os = "linux")]
mod platform {
    use std::ffi::{OsStr, OsString};
    use std::io::{PipeReader, PipeWriter, Read, Write};
    use std::os::fd::AsFd;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use nix::errno::Errno;
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
    use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify, WatchDescriptor};
    use tokio::sync::mpsc;
    use tracing::{debug, warn};

    use crate::transcript_tail::{
        TRANSCRIPT_FILE_NAME, TRANSCRIPT_FULL_FILE_NAME, transcript_logs_dir_for_session,
    };

    const LOGS_DIR_WATCH_MASK: AddWatchFlags = AddWatchFlags::IN_MODIFY
        .union(AddWatchFlags::IN_CLOSE_WRITE)
        .union(AddWatchFlags::IN_MOVED_TO)
        .union(AddWatchFlags::IN_CREATE)
        .union(AddWatchFlags::IN_DELETE_SELF)
        .union(AddWatchFlags::IN_MOVE_SELF);

    const ANCESTOR_WATCH_MASK: AddWatchFlags = AddWatchFlags::IN_CREATE
        .union(AddWatchFlags::IN_MOVED_TO)
        .union(AddWatchFlags::IN_DELETE_SELF)
        .union(AddWatchFlags::IN_MOVE_SELF);

    const INVALIDATED_EVENT_MASK: AddWatchFlags = AddWatchFlags::IN_IGNORED
        .union(AddWatchFlags::IN_DELETE_SELF)
        .union(AddWatchFlags::IN_MOVE_SELF);

    enum WatchTarget {
        LogsDir {
            wd: WatchDescriptor,
        },
        Ancestor {
            wd: WatchDescriptor,
            next_child: OsString,
        },
        Detached,
    }

    impl WatchTarget {
        const fn active_wd(&self) -> Option<WatchDescriptor> {
            match self {
                Self::LogsDir { wd } | Self::Ancestor { wd, .. } => Some(*wd),
                Self::Detached => None,
            }
        }

        const fn is_logs_dir(&self) -> bool {
            matches!(self, Self::LogsDir { .. })
        }
    }

    struct InotifyWatchState {
        logs_dir: PathBuf,
        inotify: Inotify,
        target: WatchTarget,
        watching_logs_dir: Arc<AtomicBool>,
    }

    enum WatchInvalidation {
        Intact,
        Invalidated,
    }

    struct DrainSummary {
        saw_transcript_event: bool,
        saw_ancestor_progress: bool,
        saw_overflow: bool,
        invalidation: WatchInvalidation,
    }

    impl InotifyWatchState {
        fn replace_watch(&mut self, next_target: WatchTarget) {
            let previous_wd = self.target.active_wd();
            let next_wd = next_target.active_wd();
            self.watching_logs_dir
                .store(next_target.is_logs_dir(), Ordering::Release);
            self.target = next_target;
            if let Some(old_wd) = previous_wd
                && Some(old_wd) != next_wd
                && let Err(err) = self.inotify.rm_watch(old_wd)
            {
                debug!(error = %err, "failed to remove previous agy transcript inotify watch");
            }
        }

        fn refresh_watch(&mut self) -> bool {
            let mut prev_ancestor: Option<PathBuf> = None;
            loop {
                match self.inotify.add_watch(&self.logs_dir, LOGS_DIR_WATCH_MASK) {
                    Ok(wd) => {
                        let was_logs_dir = self.target.is_logs_dir();
                        self.replace_watch(WatchTarget::LogsDir { wd });
                        return !was_logs_dir;
                    }
                    Err(Errno::ENOENT | Errno::ENOTDIR) => {}
                    Err(err) => {
                        debug!(
                            path = %self.logs_dir.display(),
                            error = %err,
                            "failed to attach agy transcript inotify watch to logs directory"
                        );
                        return false;
                    }
                }

                let Some((ancestor, next_child)) = deepest_existing_ancestor(&self.logs_dir) else {
                    self.replace_watch(WatchTarget::Detached);
                    return false;
                };
                if prev_ancestor.as_ref() == Some(&ancestor) {
                    return false;
                }
                match self.inotify.add_watch(&ancestor, ANCESTOR_WATCH_MASK) {
                    Ok(wd) => {
                        let child_path = ancestor.join(&next_child);
                        self.replace_watch(WatchTarget::Ancestor { wd, next_child });
                        if child_path.is_dir() {
                            prev_ancestor = Some(ancestor);
                            continue;
                        }
                        return false;
                    }
                    Err(Errno::ENOENT | Errno::ENOTDIR) => {
                        prev_ancestor = Some(ancestor);
                    }
                    Err(err) => {
                        debug!(
                            path = %ancestor.display(),
                            error = %err,
                            "failed to attach agy transcript inotify watch to ancestor directory"
                        );
                        return false;
                    }
                }
            }
        }

        fn drain_inotify_events(&self) -> DrainSummary {
            let mut summary = DrainSummary {
                saw_transcript_event: false,
                saw_ancestor_progress: false,
                saw_overflow: false,
                invalidation: WatchInvalidation::Intact,
            };
            loop {
                match self.inotify.read_events() {
                    Ok(events) => {
                        if events.is_empty() {
                            break;
                        }
                        for event in events {
                            if event.mask.contains(AddWatchFlags::IN_Q_OVERFLOW) {
                                summary.saw_overflow = true;
                            }
                            if event.mask.intersects(INVALIDATED_EVENT_MASK) {
                                if self.target.active_wd() == Some(event.wd) {
                                    summary.invalidation = WatchInvalidation::Invalidated;
                                }
                                continue;
                            }
                            match &self.target {
                                WatchTarget::LogsDir { wd } if event.wd == *wd => {
                                    if event.name.as_deref()
                                        == Some(OsStr::new(TRANSCRIPT_FILE_NAME))
                                        || event.name.as_deref()
                                            == Some(OsStr::new(TRANSCRIPT_FULL_FILE_NAME))
                                    {
                                        summary.saw_transcript_event = true;
                                    }
                                }
                                WatchTarget::Ancestor { wd, next_child } if event.wd == *wd => {
                                    if event.name.as_deref() == Some(next_child.as_os_str()) {
                                        summary.saw_ancestor_progress = true;
                                    }
                                }
                                WatchTarget::LogsDir { .. }
                                | WatchTarget::Ancestor { .. }
                                | WatchTarget::Detached => {}
                            }
                        }
                    }
                    Err(Errno::EAGAIN) => break,
                    Err(err) => {
                        warn!(error = %err, "failed to read agy transcript inotify events");
                        break;
                    }
                }
            }
            summary
        }

        fn handle_inotify_readable(&mut self) -> bool {
            let summary = self.drain_inotify_events();
            let invalidated = matches!(summary.invalidation, WatchInvalidation::Invalidated);
            if invalidated {
                self.watching_logs_dir.store(false, Ordering::Release);
                self.target = WatchTarget::Detached;
            }
            let newly_watching_logs = if invalidated
                || summary.saw_ancestor_progress
                || (!self.target.is_logs_dir() && summary.saw_overflow)
                || matches!(self.target, WatchTarget::Detached)
            {
                self.refresh_watch()
            } else {
                false
            };
            summary.saw_transcript_event
                || newly_watching_logs
                || (summary.saw_overflow && self.target.is_logs_dir())
        }
    }

    fn run_watcher_loop(
        mut state: InotifyWatchState,
        mut wake_rx: PipeReader,
        wake_pending: &AtomicBool,
        notify_tx: &mpsc::UnboundedSender<()>,
    ) {
        let mut wake_buf = [0u8; 64];
        loop {
            let (inotify_revents, wake_revents) = {
                let mut fds = [
                    PollFd::new(state.inotify.as_fd(), PollFlags::POLLIN),
                    PollFd::new(wake_rx.as_fd(), PollFlags::POLLIN),
                ];
                match poll(&mut fds, PollTimeout::NONE) {
                    Ok(_) => (
                        fds[0].revents().unwrap_or_else(PollFlags::empty),
                        fds[1].revents().unwrap_or_else(PollFlags::empty),
                    ),
                    Err(Errno::EINTR) => continue,
                    Err(err) => {
                        warn!(error = %err, "agy transcript inotify poll failed");
                        break;
                    }
                }
            };

            if wake_revents
                .intersects(PollFlags::POLLHUP | PollFlags::POLLERR | PollFlags::POLLNVAL)
            {
                break;
            }
            let mut should_notify = false;
            if wake_revents.contains(PollFlags::POLLIN) {
                match wake_rx.read(&mut wake_buf) {
                    Ok(0) => break,
                    Ok(_) => {
                        wake_pending.store(false, Ordering::Release);
                        if !state.target.is_logs_dir() && state.refresh_watch() {
                            should_notify = true;
                        }
                    }
                    Err(err) => {
                        debug!(error = %err, "agy transcript wake pipe read failed");
                        break;
                    }
                }
            }
            if inotify_revents.intersects(PollFlags::POLLERR | PollFlags::POLLNVAL) {
                break;
            }
            if inotify_revents.contains(PollFlags::POLLIN) && state.handle_inotify_readable() {
                should_notify = true;
            }
            if should_notify && notify_tx.send(()).is_err() {
                break;
            }
        }
    }

    fn deepest_existing_ancestor(target: &Path) -> Option<(PathBuf, OsString)> {
        let mut current = target;
        while let Some(parent) = current.parent() {
            if parent.as_os_str().is_empty() {
                return None;
            }
            if parent.is_dir() {
                let next_child = current.file_name()?.to_os_string();
                return Some((parent.to_path_buf(), next_child));
            }
            current = parent;
        }
        None
    }

    pub(super) struct LinuxTranscriptWatcher {
        notify_rx: mpsc::UnboundedReceiver<()>,
        watching_logs_dir: Arc<AtomicBool>,
        wake_pending: Arc<AtomicBool>,
        wake_tx: Option<PipeWriter>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for LinuxTranscriptWatcher {
        fn drop(&mut self) {
            drop(self.wake_tx.take());
            if let Some(handle) = self.thread.take()
                && let Err(err) = handle.join()
            {
                debug!(
                    ?err,
                    "agy transcript watcher thread panicked during shutdown"
                );
            }
        }
    }

    pub(crate) struct TranscriptWatcher {
        pub(super) logs_dir: Option<PathBuf>,
        pub(super) inner: Option<LinuxTranscriptWatcher>,
    }

    fn start_linux_watcher(logs_dir: PathBuf) -> Option<(LinuxTranscriptWatcher, bool)> {
        let inotify = match Inotify::init(InitFlags::IN_NONBLOCK | InitFlags::IN_CLOEXEC) {
            Ok(inotify) => inotify,
            Err(err) => {
                warn!(error = %err, "failed to initialize agy transcript inotify watcher");
                return None;
            }
        };
        let (wake_rx, wake_tx) = match std::io::pipe() {
            Ok(pair) => pair,
            Err(err) => {
                warn!(error = %err, "failed to create agy transcript watcher wake pipe");
                return None;
            }
        };
        let watching_logs_dir = Arc::new(AtomicBool::new(false));
        let mut state = InotifyWatchState {
            logs_dir,
            inotify,
            target: WatchTarget::Detached,
            watching_logs_dir: Arc::clone(&watching_logs_dir),
        };
        let attached_logs_dir = state.refresh_watch();
        debug!(
            logs_dir = %state.logs_dir.display(),
            attached_logs_dir,
            "initialized agy transcript watcher"
        );
        let wake_pending = Arc::new(AtomicBool::new(false));
        let (notify_tx, notify_rx) = mpsc::unbounded_channel();
        let thread_wake_pending = Arc::clone(&wake_pending);
        let thread = match std::thread::Builder::new()
            .name("agy-tx-watch".to_owned())
            .spawn(move || {
                run_watcher_loop(state, wake_rx, &thread_wake_pending, &notify_tx);
            }) {
            Ok(handle) => handle,
            Err(err) => {
                warn!(error = %err, "failed to spawn agy transcript watcher thread");
                return None;
            }
        };
        Some((
            LinuxTranscriptWatcher {
                notify_rx,
                watching_logs_dir,
                wake_pending,
                wake_tx: Some(wake_tx),
                thread: Some(thread),
            },
            attached_logs_dir,
        ))
    }

    impl TranscriptWatcher {
        #[must_use]
        pub(crate) fn new(brain_dir: Option<&Path>, session_id: &str) -> Self {
            let logs_dir = transcript_logs_dir_for_session(brain_dir, session_id);
            let inner = logs_dir
                .clone()
                .and_then(start_linux_watcher)
                .map(|(watcher, _)| watcher);
            Self { logs_dir, inner }
        }

        #[must_use]
        pub(crate) const fn is_active(&self) -> bool {
            self.inner.is_some()
        }

        pub(crate) fn ensure_watching(&mut self) -> bool {
            if self.inner.is_none() {
                return self.restart_watcher();
            }
            let Some(inner) = self.inner.as_mut() else {
                return false;
            };
            if inner.watching_logs_dir.load(Ordering::Acquire) {
                return false;
            }
            if inner.wake_pending.swap(true, Ordering::AcqRel) {
                return false;
            }
            if let Some(wake_tx) = inner.wake_tx.as_mut()
                && let Err(err) = wake_tx.write_all(&[1])
            {
                inner.wake_pending.store(false, Ordering::Release);
                debug!(error = %err, "failed to wake agy transcript watcher; restarting");
                self.inner = None;
                return self.restart_watcher();
            }
            false
        }

        fn restart_watcher(&mut self) -> bool {
            let Some(logs_dir) = self.logs_dir.clone() else {
                return false;
            };
            let Some((watcher, attached_logs_dir)) = start_linux_watcher(logs_dir) else {
                return false;
            };
            self.inner = Some(watcher);
            attached_logs_dir
        }

        pub(crate) async fn wait_for_change(&mut self) -> bool {
            let Some(inner) = self.inner.as_mut() else {
                std::future::pending::<()>().await;
                return false;
            };
            if inner.notify_rx.recv().await.is_none() {
                self.inner = None;
                return false;
            }
            while inner.notify_rx.try_recv().is_ok() {}
            true
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod platform {
    use std::path::Path;

    pub(crate) struct TranscriptWatcher;

    impl TranscriptWatcher {
        #[must_use]
        pub(crate) const fn new(_brain_dir: Option<&Path>, _session_id: &str) -> Self {
            Self
        }

        #[must_use]
        pub(crate) const fn is_active(&self) -> bool {
            false
        }

        pub(crate) const fn ensure_watching(&mut self) -> bool {
            false
        }

        pub(crate) async fn wait_for_change(&mut self) -> bool {
            std::future::pending::<()>().await;
            false
        }
    }
}

pub(crate) use platform::TranscriptWatcher;

#[cfg(test)]
mod tests;
