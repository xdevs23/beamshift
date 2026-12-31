// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::BoardSnapshot;

pub(super) fn snapshot_contains_snippet(snapshot: Option<&BoardSnapshot>, snippet_id: i64) -> bool {
    snapshot.is_some_and(|snapshot| {
        snapshot
            .task_snippets
            .iter()
            .any(|snippet| snippet.id == snippet_id)
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuoteSavePhase {
    Idle,
    Submitting {
        attempt: u64,
    },
    AwaitingSnapshot {
        snippet_id: i64,
        target_task_id: i64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum QuoteSubmitResolution {
    Ignored,
    AwaitingConfirmation,
    Confirmed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct QuoteSaveFlow {
    owner_task_id: Option<i64>,
    phase: QuoteSavePhase,
    next_attempt: u64,
}

impl QuoteSaveFlow {
    pub(super) const fn new(owner_task_id: Option<i64>) -> Self {
        Self {
            owner_task_id,
            phase: QuoteSavePhase::Idle,
            next_attempt: 0,
        }
    }

    pub(super) const fn is_busy(self) -> bool {
        !matches!(self.phase, QuoteSavePhase::Idle)
    }

    pub(super) const fn is_awaiting_snapshot(self) -> bool {
        matches!(self.phase, QuoteSavePhase::AwaitingSnapshot { .. })
    }

    pub(super) const fn can_dismiss(self) -> bool {
        !matches!(self.phase, QuoteSavePhase::Submitting { .. })
    }

    pub(super) const fn awaiting_snippet_id(self) -> Option<i64> {
        match self.phase {
            QuoteSavePhase::AwaitingSnapshot { snippet_id, .. } => Some(snippet_id),
            QuoteSavePhase::Idle | QuoteSavePhase::Submitting { .. } => None,
        }
    }

    pub(super) fn begin_submit(&mut self) -> Option<u64> {
        if self.is_busy() {
            return None;
        }
        self.next_attempt = self.next_attempt.wrapping_add(1);
        let attempt = self.next_attempt;
        self.phase = QuoteSavePhase::Submitting { attempt };
        Some(attempt)
    }

    pub(super) fn on_create_succeeded(
        &mut self,
        attempt: u64,
        snippet_id: i64,
        target_task_id: i64,
        snapshot: Option<&BoardSnapshot>,
    ) -> QuoteSubmitResolution {
        let QuoteSavePhase::Submitting {
            attempt: active_attempt,
        } = self.phase
        else {
            return QuoteSubmitResolution::Ignored;
        };
        if active_attempt != attempt {
            return QuoteSubmitResolution::Ignored;
        }
        if snapshot_contains_snippet(snapshot, snippet_id) {
            self.phase = QuoteSavePhase::Idle;
            QuoteSubmitResolution::Confirmed
        } else {
            self.phase = QuoteSavePhase::AwaitingSnapshot {
                snippet_id,
                target_task_id,
            };
            QuoteSubmitResolution::AwaitingConfirmation
        }
    }

    pub(super) fn on_create_failed(&mut self, attempt: u64) -> bool {
        match self.phase {
            QuoteSavePhase::Submitting {
                attempt: active_attempt,
            } if active_attempt == attempt => {
                self.phase = QuoteSavePhase::Idle;
                true
            }
            QuoteSavePhase::Idle
            | QuoteSavePhase::Submitting { .. }
            | QuoteSavePhase::AwaitingSnapshot { .. } => false,
        }
    }

    pub(super) fn on_snapshot(&mut self, snapshot: Option<&BoardSnapshot>) -> bool {
        match self.phase {
            QuoteSavePhase::AwaitingSnapshot { snippet_id, .. }
                if snapshot_contains_snippet(snapshot, snippet_id) =>
            {
                self.phase = QuoteSavePhase::Idle;
                true
            }
            QuoteSavePhase::Idle
            | QuoteSavePhase::Submitting { .. }
            | QuoteSavePhase::AwaitingSnapshot { .. } => false,
        }
    }

    pub(super) fn on_targets_changed(&mut self, valid_task_ids: &[i64]) -> bool {
        match self.phase {
            QuoteSavePhase::AwaitingSnapshot { target_task_id, .. }
                if !valid_task_ids.contains(&target_task_id) =>
            {
                self.phase = QuoteSavePhase::Idle;
                true
            }
            QuoteSavePhase::Idle
            | QuoteSavePhase::Submitting { .. }
            | QuoteSavePhase::AwaitingSnapshot { .. } => false,
        }
    }

    pub(super) fn on_inspected_task_changed(&mut self, current_task_id: Option<i64>) -> bool {
        if current_task_id == self.owner_task_id {
            return false;
        }
        self.owner_task_id = current_task_id;
        self.phase = QuoteSavePhase::Idle;
        true
    }

    pub(super) fn reset(&mut self) {
        self.phase = QuoteSavePhase::Idle;
    }
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{
        BoardSnapshot, ProjectSessionMutexDto, StatusBuckets, TaskSnippetRecord,
    };

    use super::{QuoteSaveFlow, QuoteSubmitResolution};

    fn snapshot_with_snippets(ids: &[i64]) -> BoardSnapshot {
        BoardSnapshot {
            project_id: String::from("proj-quotes"),
            milestones: Vec::new(),
            unassigned: StatusBuckets::default(),
            task_relations: Vec::new(),
            milestone_dependencies: Vec::new(),
            task_snippets: ids
                .iter()
                .map(|&id| TaskSnippetRecord {
                    id,
                    project_id: String::from("proj-quotes"),
                    task_id: 10,
                    content: format!("Quote #{id}"),
                    source: String::from("User"),
                    created_at: 1,
                    updated_at: 1,
                })
                .collect(),
            drafts: Vec::new(),
            evidence: Vec::new(),
            comments: Vec::new(),
            requests: Vec::new(),
            session_mutex: ProjectSessionMutexDto::default(),
        }
    }

    #[test]
    fn quote_save_flow_waits_for_created_snippet_in_live_snapshot() {
        let mut flow = QuoteSaveFlow::new(Some(10));
        assert!(!flow.is_busy());
        assert_eq!(flow.awaiting_snippet_id(), None);

        let attempt = flow.begin_submit();
        assert_eq!(attempt, Some(1));
        assert!(flow.is_busy());
        assert_eq!(flow.begin_submit(), None);

        let before = snapshot_with_snippets(&[40]);
        assert!(!flow.can_dismiss());
        assert_eq!(
            flow.on_create_succeeded(1, 42, 10, Some(&before)),
            QuoteSubmitResolution::AwaitingConfirmation
        );
        assert!(flow.is_busy());
        assert!(flow.is_awaiting_snapshot());
        assert!(flow.can_dismiss());
        assert_eq!(flow.awaiting_snippet_id(), Some(42));

        let unrelated = snapshot_with_snippets(&[40, 41]);
        assert!(!flow.on_snapshot(Some(&unrelated)));
        assert!(flow.is_busy());
        assert_eq!(flow.awaiting_snippet_id(), Some(42));

        let confirmed = snapshot_with_snippets(&[40, 41, 42]);
        assert!(flow.on_snapshot(Some(&confirmed)));
        assert!(!flow.is_busy());
        assert_eq!(flow.awaiting_snippet_id(), None);
    }

    #[test]
    fn quote_save_flow_confirms_immediately_when_snapshot_already_has_snippet() {
        let mut flow = QuoteSaveFlow::new(Some(10));
        let attempt = flow.begin_submit();
        assert_eq!(attempt, Some(1));

        let already_synced = snapshot_with_snippets(&[42]);
        assert_eq!(
            flow.on_create_succeeded(1, 42, 10, Some(&already_synced)),
            QuoteSubmitResolution::Confirmed
        );
        assert!(!flow.is_busy());
        assert_eq!(flow.awaiting_snippet_id(), None);
    }

    #[test]
    fn quote_save_flow_resets_on_task_switch_and_ignores_stale_responses() {
        let mut flow = QuoteSaveFlow::new(Some(10));
        assert_eq!(flow.begin_submit(), Some(1));
        assert!(!flow.on_inspected_task_changed(Some(10)));
        assert!(flow.is_busy());

        assert!(flow.on_inspected_task_changed(Some(11)));
        assert!(!flow.is_busy());
        assert_eq!(
            flow.on_create_succeeded(1, 42, 10, Some(&snapshot_with_snippets(&[]))),
            QuoteSubmitResolution::Ignored
        );
        assert!(!flow.is_busy());

        assert_eq!(flow.begin_submit(), Some(2));
        assert_eq!(
            flow.on_create_succeeded(2, 55, 11, Some(&snapshot_with_snippets(&[]))),
            QuoteSubmitResolution::AwaitingConfirmation
        );
        assert!(flow.on_inspected_task_changed(None));
        assert!(!flow.is_busy());
        assert_eq!(flow.awaiting_snippet_id(), None);
    }

    #[test]
    fn quote_save_flow_releases_when_target_subtask_disappears() {
        let mut flow = QuoteSaveFlow::new(Some(10));
        assert_eq!(flow.begin_submit(), Some(1));
        assert_eq!(
            flow.on_create_succeeded(1, 77, 15, Some(&snapshot_with_snippets(&[]))),
            QuoteSubmitResolution::AwaitingConfirmation
        );
        assert!(!flow.on_targets_changed(&[10, 15]));
        assert!(flow.is_awaiting_snapshot());
        assert!(flow.on_targets_changed(&[10]));
        assert!(!flow.is_busy());
        assert_eq!(flow.awaiting_snippet_id(), None);
    }

    #[test]
    fn quote_save_flow_recovers_after_request_failure() {
        let mut flow = QuoteSaveFlow::new(Some(10));
        assert_eq!(flow.begin_submit(), Some(1));
        assert!(!flow.on_create_failed(99));
        assert!(flow.is_busy());

        assert!(flow.on_create_failed(1));
        assert!(!flow.is_busy());
        assert_eq!(flow.begin_submit(), Some(2));
        assert!(flow.is_busy());
    }
}
