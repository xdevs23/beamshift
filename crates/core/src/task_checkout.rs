// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;

use crate::board::TaskId;
use crate::ledger::ConversationId;
use crate::project::ProjectId;
use crate::worktree::WorktreeId;

const MAX_TASK_BRANCH_SLUG_LEN: usize = 36;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskCheckout {
    pub task_id: TaskId,
    pub project_id: ProjectId,
    pub worktree_id: WorktreeId,
    pub conversation_id: Option<ConversationId>,
    pub branch: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTaskCheckout {
    pub task_id: TaskId,
    pub project_id: ProjectId,
    pub worktree_id: WorktreeId,
    pub conversation_id: Option<ConversationId>,
    pub branch: String,
}

pub trait TaskCheckoutStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    fn list_project_task_checkouts(
        &self,
        project_id: &ProjectId,
    ) -> Result<Vec<TaskCheckout>, Self::Error>;

    fn get_task_checkout(&self, task_id: TaskId) -> Result<Option<TaskCheckout>, Self::Error>;

    fn get_task_checkout_by_conversation(
        &self,
        conversation_id: ConversationId,
    ) -> Result<Option<TaskCheckout>, Self::Error>;

    fn get_task_checkout_by_worktree(
        &self,
        worktree_id: &WorktreeId,
    ) -> Result<Option<TaskCheckout>, Self::Error>;

    fn create_task_checkout(&self, input: &NewTaskCheckout) -> Result<TaskCheckout, Self::Error>;

    fn update_task_checkout_conversation(
        &self,
        task_id: TaskId,
        conversation_id: Option<ConversationId>,
    ) -> Result<Option<TaskCheckout>, Self::Error>;

    fn delete_task_checkout(&self, task_id: TaskId) -> Result<bool, Self::Error>;
}

#[must_use]
pub fn build_task_branch_name(task_id: TaskId, title: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in title.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            if slug.len() >= MAX_TASK_BRANCH_SLUG_LEN {
                break;
            }
            slug.push(lower);
            prev_dash = false;
        } else if !slug.is_empty() && !prev_dash {
            if slug.len() + 1 >= MAX_TASK_BRANCH_SLUG_LEN {
                break;
            }
            slug.push('-');
            prev_dash = true;
        }
    }
    let trimmed = slug.trim_matches('-');
    let clean = trimmed
        .strip_suffix(".lock")
        .unwrap_or(trimmed)
        .trim_matches('-');
    if clean.is_empty() {
        format!("task/{}", task_id.as_i64())
    } else {
        format!("task/{}-{clean}", task_id.as_i64())
    }
}

#[cfg(test)]
mod tests {
    use super::build_task_branch_name;
    use crate::board::TaskId;

    #[test]
    fn builds_clean_task_branch_names() {
        assert_eq!(
            build_task_branch_name(TaskId::new(266), "Unify local folders & Managed Git!"),
            "task/266-unify-local-folders-managed-git"
        );
        assert_eq!(
            build_task_branch_name(TaskId::new(12), "   ...///   "),
            "task/12"
        );
        let long = build_task_branch_name(
            TaskId::new(7),
            "Implement a very long task title that should be truncated cleanly without trailing dashes",
        );
        assert!(long.starts_with("task/7-"));
        assert!(!long.ends_with('-'));
        assert!(long.len() <= "task/7-".len() + 36);
    }
}
