// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MutexBlockerKind {
    CodingSession,
    TerminalTab,
    RunningVm,
    TaskClaim,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MutexBlocker {
    pub kind: MutexBlockerKind,
    pub label: String,
}

impl MutexBlocker {
    #[must_use]
    pub fn new(kind: MutexBlockerKind, label: impl Into<String>) -> Self {
        Self {
            kind,
            label: label.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionLaunchKind {
    Managed,
    Manual,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectSessionMutexState {
    Idle,
    ManagedActive { sessions: Vec<MutexBlocker> },
    ManualActive { sessions: Vec<MutexBlocker> },
    Unknown,
}

impl ProjectSessionMutexState {
    #[must_use]
    pub fn blocking_labels(&self) -> Vec<String> {
        let sessions = match self {
            Self::Idle | Self::Unknown => return Vec::new(),
            Self::ManagedActive { sessions } | Self::ManualActive { sessions } => sessions,
        };
        dedup_labels(sessions)
    }

    #[must_use]
    pub const fn is_managed_blocked(&self) -> bool {
        matches!(self, Self::ManualActive { .. } | Self::Unknown)
    }

    #[must_use]
    pub const fn is_manual_blocked(&self) -> bool {
        matches!(self, Self::ManagedActive { .. } | Self::Unknown)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectSessionMutexSnapshot {
    pub managed: Vec<MutexBlocker>,
    pub manual: Vec<MutexBlocker>,
    pub unknown: bool,
}

impl ProjectSessionMutexSnapshot {
    #[must_use]
    pub fn new(managed: Vec<MutexBlocker>, manual: Vec<MutexBlocker>) -> Self {
        Self {
            managed: dedup_blockers(managed),
            manual: dedup_blockers(manual),
            unknown: false,
        }
    }

    #[must_use]
    pub const fn unknown() -> Self {
        Self {
            managed: Vec::new(),
            manual: Vec::new(),
            unknown: true,
        }
    }

    #[must_use]
    pub fn state(&self) -> ProjectSessionMutexState {
        if self.unknown {
            ProjectSessionMutexState::Unknown
        } else if !self.manual.is_empty() {
            ProjectSessionMutexState::ManualActive {
                sessions: self.manual.clone(),
            }
        } else if !self.managed.is_empty() {
            ProjectSessionMutexState::ManagedActive {
                sessions: self.managed.clone(),
            }
        } else {
            ProjectSessionMutexState::Idle
        }
    }

    pub fn check_launch(&self, requested: SessionLaunchKind) -> Result<(), SessionMutexConflict> {
        if self.unknown {
            return Err(SessionMutexConflict {
                requested,
                blockers: Vec::new(),
                unknown: true,
            });
        }
        match requested {
            SessionLaunchKind::Managed if !self.manual.is_empty() => Err(SessionMutexConflict {
                requested,
                blockers: self.manual.clone(),
                unknown: false,
            }),
            SessionLaunchKind::Manual if !self.managed.is_empty() => Err(SessionMutexConflict {
                requested,
                blockers: self.managed.clone(),
                unknown: false,
            }),
            SessionLaunchKind::Managed | SessionLaunchKind::Manual => Ok(()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionMutexConflict {
    pub requested: SessionLaunchKind,
    pub blockers: Vec<MutexBlocker>,
    pub unknown: bool,
}

impl SessionMutexConflict {
    #[must_use]
    pub fn blocking_labels(&self) -> Vec<String> {
        dedup_labels(&self.blockers)
    }
}

impl fmt::Display for SessionMutexConflict {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.unknown {
            return formatter.write_str(
                "Cannot verify active project sessions right now. Try again once session state is available.",
            );
        }
        let labels = self.blocking_labels().join(", ");
        match self.requested {
            SessionLaunchKind::Managed => write!(
                formatter,
                "Cannot start a managed checkout session while manual in-checkout session is active ({labels}). Close it first."
            ),
            SessionLaunchKind::Manual => write!(
                formatter,
                "Cannot open a manual in-checkout session while managed checkout session is active ({labels}). Stop managed sessions first."
            ),
        }
    }
}

impl Error for SessionMutexConflict {}

fn dedup_blockers(blockers: Vec<MutexBlocker>) -> Vec<MutexBlocker> {
    let mut out = Vec::with_capacity(blockers.len());
    for blocker in blockers {
        if !out
            .iter()
            .any(|existing: &MutexBlocker| existing.label == blocker.label)
        {
            out.push(blocker);
        }
    }
    out
}

fn dedup_labels(blockers: &[MutexBlocker]) -> Vec<String> {
    let mut labels = Vec::with_capacity(blockers.len());
    for blocker in blockers {
        if !labels.iter().any(|existing| existing == &blocker.label) {
            labels.push(blocker.label.clone());
        }
    }
    labels
}

#[cfg(test)]
mod tests {
    use super::{
        MutexBlocker, MutexBlockerKind, ProjectSessionMutexSnapshot, ProjectSessionMutexState,
        SessionLaunchKind,
    };

    #[test]
    fn idle_allows_both_managed_and_manual_launches() {
        let snap = ProjectSessionMutexSnapshot::default();
        assert_eq!(snap.state(), ProjectSessionMutexState::Idle);
        assert!(snap.check_launch(SessionLaunchKind::Managed).is_ok());
        assert!(snap.check_launch(SessionLaunchKind::Manual).is_ok());
    }

    #[test]
    fn managed_active_allows_more_managed_and_blocks_manual() {
        let snap = ProjectSessionMutexSnapshot::new(
            vec![MutexBlocker::new(
                MutexBlockerKind::CodingSession,
                "Session #38",
            )],
            Vec::new(),
        );
        assert!(snap.state().is_manual_blocked());
        assert!(!snap.state().is_managed_blocked());
        assert!(snap.check_launch(SessionLaunchKind::Managed).is_ok());
        let conflict = snap.check_launch(SessionLaunchKind::Manual).err();
        assert!(conflict.is_some());
        if let Some(err) = conflict {
            assert_eq!(err.blocking_labels(), vec![String::from("Session #38")]);
            assert!(err.to_string().contains("Session #38"));
        }
    }

    #[test]
    fn manual_active_allows_manual_and_blocks_managed() {
        let snap = ProjectSessionMutexSnapshot::new(
            Vec::new(),
            vec![MutexBlocker::new(
                MutexBlockerKind::TerminalTab,
                "Terminal #abcd",
            )],
        );
        assert!(snap.state().is_managed_blocked());
        assert!(!snap.state().is_manual_blocked());
        assert!(snap.check_launch(SessionLaunchKind::Manual).is_ok());
        let conflict = snap.check_launch(SessionLaunchKind::Managed).err();
        assert!(conflict.is_some());
        if let Some(err) = conflict {
            assert_eq!(err.blocking_labels(), vec![String::from("Terminal #abcd")]);
            assert!(err.to_string().contains("Terminal #abcd"));
        }
    }

    #[test]
    fn unknown_state_fails_closed_for_both_managed_and_manual() {
        let snap = ProjectSessionMutexSnapshot::unknown();
        assert_eq!(snap.state(), ProjectSessionMutexState::Unknown);
        assert!(snap.state().is_managed_blocked());
        assert!(snap.state().is_manual_blocked());
        assert!(snap.check_launch(SessionLaunchKind::Managed).is_err());
        assert!(snap.check_launch(SessionLaunchKind::Manual).is_err());
    }
}
