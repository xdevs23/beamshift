// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::sync::Arc;

use beamshift_core::change::{ChangeScope, ChangeSignal, ChangeTopic};
use beamshift_core::ledger::{
    Block, BlockPayload, CasOutcome, Conversation, ConversationId, ConversationKind,
    InjectedContextItem, InjectedItemKind, LedgerStore, NewBlock, Role, SkillInjectionPhase,
};
use beamshift_core::subagent::{SubagentId, SubagentStatus, SubagentStore};
use tokio::task;
use tracing::{debug, warn};

use crate::ledger_projection::{
    announced_injection_keys, blocks_since_last_compaction, build_model_guidance_items,
    build_skill_injection_items, filter_unannounced_model_guidance, filter_unannounced_skills,
    latest_announced_item_content,
};
use crate::manager_attachments::WORKSPACE_ATTACHMENTS_DIR;
use crate::manager_vm::{MANAGER_PROJECT_MOUNT_PATH, ManagerVmLease};
use crate::model_identity::ModelAliasIndex;

use super::error::ManagerRunnerError;
use super::prompt::{
    DirectSubagentStatus, TrailingUserPrompt, extract_trailing_user_prompt,
    format_autonomous_notification,
};
use super::{ManagerRunner, PreparedTurnDispatch};

pub(super) const WORKSPACE_ENVIRONMENT_ITEM_ID: &str = "workspace-environment";
const WORKSPACE_ENVIRONMENT_ITEM_TITLE: &str = "Workspace Environment";

#[derive(Debug)]
pub(super) enum WaitingGuidancePersistOutcome {
    NotNeeded,
    Committed(Vec<Block>),
    Aborted,
}

enum WaitingGuidanceCasResult {
    Committed(Vec<Block>),
    AlreadyAnnounced(Vec<Block>),
    Aborted,
}

pub(super) fn build_workspace_environment_item(
    kind: ConversationKind,
    lease: &ManagerVmLease,
    vcs_summary: Option<&str>,
) -> Result<InjectedContextItem, ManagerRunnerError> {
    let mut content = match kind {
        ConversationKind::Coding => {
            let project_dir = lease
                .mounted_project_dir
                .as_deref()
                .ok_or(ManagerRunnerError::CodingWorktreeMissing)?;
            let project_dir_str = project_dir
                .to_str()
                .ok_or(ManagerRunnerError::InvalidPathEncoding { kind: "project" })?;
            let attachments_dir = lease.workspace_dir.join(WORKSPACE_ATTACHMENTS_DIR);
            let attachments_str =
                attachments_dir
                    .to_str()
                    .ok_or(ManagerRunnerError::InvalidPathEncoding {
                        kind: "attachments",
                    })?;
            format!(
                "Your read-write project working directory is `{project_dir_str}`. User-uploaded attachments for this session are stored in `{attachments_str}`."
            )
        }
        ConversationKind::Scratch => {
            let scratch_dir = lease
                .mounted_project_dir
                .as_deref()
                .ok_or(ManagerRunnerError::ScratchSessionMissing)?;
            let scratch_dir_str = scratch_dir
                .to_str()
                .ok_or(ManagerRunnerError::InvalidPathEncoding { kind: "scratch" })?;
            let attachments_dir = lease.workspace_dir.join(WORKSPACE_ATTACHMENTS_DIR);
            let attachments_str =
                attachments_dir
                    .to_str()
                    .ok_or(ManagerRunnerError::InvalidPathEncoding {
                        kind: "attachments",
                    })?;
            format!(
                "Your temporary read-write working directory is `{scratch_dir_str}`; its contents are discarded when this VM stops. User-uploaded attachments for this session are stored in `{attachments_str}`."
            )
        }
        ConversationKind::Manager | ConversationKind::Subagent => {
            match (lease.has_git_dir(), lease.has_project_dir()) {
                (true, true) => format!(
                    "A read-only checkout of the project's primary default-branch worktree is mounted at {MANAGER_PROJECT_MOUNT_PATH}; browse and read source files directly there. A read-only Git repository is mounted at /repo.git; run read-only git commands against /repo.git rather than {MANAGER_PROJECT_MOUNT_PATH} because {MANAGER_PROJECT_MOUNT_PATH}/.git references a host path that is unavailable inside the VM."
                ),
                (false, true) => format!(
                    "A read-only view of the project's local working tree is mounted at {MANAGER_PROJECT_MOUNT_PATH}; inspect source files there read-only."
                ),
                (true, false) => String::from(
                    "A read-only Git mirror of the project repository is mounted at /repo.git; inspect code or history with read-only git commands against it.",
                ),
                (false, false) => String::from(
                    "No read-only project checkout or Git repository is currently mounted in this VM.",
                ),
            }
        }
    };
    if let Some(vcs) = vcs_summary.map(str::trim).filter(|s| !s.is_empty()) {
        content.push(' ');
        content.push_str(vcs);
    }
    Ok(InjectedContextItem {
        id: String::from(WORKSPACE_ENVIRONMENT_ITEM_ID),
        title: String::from(WORKSPACE_ENVIRONMENT_ITEM_TITLE),
        kind: InjectedItemKind::Environment,
        content,
    })
}

async fn resolve_turn_vcs_summary(dispatch: &PreparedTurnDispatch) -> Option<String> {
    if !matches!(
        dispatch.ctx.conversation.kind,
        ConversationKind::Coding | ConversationKind::Manager
    ) {
        return None;
    }
    let project_dir = dispatch.lease.mounted_project_dir.as_deref()?;
    let topology = crate::workspace_vcs::inspect_workspace_topology_async(project_dir).await;
    Some(super::prompt::format_workspace_vcs_context(&topology))
}

fn collect_skill_context_text(blocks: &[Block], trailing: &TrailingUserPrompt) -> String {
    let window = blocks_since_last_compaction(blocks);
    let has_assistant_reply = window.iter().any(|block| {
        matches!(
            block.payload,
            BlockPayload::Text {
                role: Role::Assistant,
                ..
            }
        )
    });
    if has_assistant_reply {
        return trailing.trigger_text().to_owned();
    }
    let window_text = window
        .iter()
        .filter_map(|block| match &block.payload {
            BlockPayload::Text {
                role: Role::User,
                content,
                ..
            } if !content.trim().is_empty() => Some(content.trim().to_owned()),
            other => format_autonomous_notification(other),
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    if window_text.is_empty() {
        trailing.trigger_text().to_owned()
    } else {
        window_text
    }
}

impl ManagerRunner {
    async fn resolve_unannounced_turn_skills(
        &self,
        dispatch: &PreparedTurnDispatch,
        announced: &BTreeSet<(InjectedItemKind, String)>,
    ) -> Result<Vec<&'static beamshift_skills::SkillEntry>, ManagerRunnerError> {
        let resolved = match dispatch.ctx.conversation.kind {
            ConversationKind::Coding => {
                let Some(project_dir) = dispatch.lease.mounted_project_dir.clone() else {
                    return Ok(Vec::new());
                };
                let context_text =
                    collect_skill_context_text(&dispatch.ctx.blocks, &dispatch.trailing_prompt);
                let store = Arc::clone(&self.store);
                let project_id = dispatch.ctx.conversation.project_id.clone();
                let conv_id = dispatch.ctx.conversation.id;
                task::spawn_blocking(move || {
                    crate::skill_detect::resolve_coding_skills_sync(
                        &project_dir,
                        &store,
                        project_id.as_ref(),
                        conv_id,
                        &context_text,
                    )
                })
                .await
                .map_err(|source| ManagerRunnerError::BlockingTask {
                    operation: "resolve coding skills",
                    source,
                })?
            }
            ConversationKind::Scratch => beamshift_skills::resolve_skills(
                &beamshift_skills::SkillResolutionRequest::for_role(
                    beamshift_skills::SkillRole::Scratch,
                ),
            ),
            ConversationKind::Manager | ConversationKind::Subagent => {
                beamshift_skills::resolve_skills(
                    &beamshift_skills::SkillResolutionRequest::for_role(
                        beamshift_skills::SkillRole::ProjectManager,
                    ),
                )
            }
        };
        Ok(filter_unannounced_skills(resolved.active, announced))
    }

    async fn resolve_unannounced_subagent_guidance(
        &self,
        notified_ids: &[SubagentId],
        direct_subagents: &[DirectSubagentStatus],
        announced: &BTreeSet<(InjectedItemKind, String)>,
    ) -> Vec<&'static beamshift_skills::ModelGuidanceEntry> {
        if notified_ids.is_empty() {
            return Vec::new();
        }
        let mut models = Vec::new();
        let mut orphan_ids = Vec::new();
        for &id in notified_ids {
            if let Some(sub) = direct_subagents.iter().find(|sub| sub.id == id) {
                if sub.status != SubagentStatus::Running {
                    models.push(sub.model.clone());
                }
            } else {
                orphan_ids.push(id);
            }
        }
        if !orphan_ids.is_empty()
            && let Some(orphan_models) = self.load_subagent_models(&orphan_ids).await
        {
            models.extend(orphan_models);
        }
        filter_unannounced_model_guidance(
            beamshift_skills::resolve_guidance_for_models(
                models
                    .iter()
                    .map(beamshift_harness::CanonicalModelSlug::as_str),
            ),
            announced,
        )
    }

    pub(super) async fn persist_turn_skill_injections(
        &self,
        conv_id: ConversationId,
        dispatch: &mut PreparedTurnDispatch,
        direct_subagents: &[DirectSubagentStatus],
    ) -> Result<(), ManagerRunnerError> {
        let announced = announced_injection_keys(&dispatch.ctx.blocks);
        let has_announced_session_context = announced.iter().any(|(kind, _)| {
            matches!(
                *kind,
                InjectedItemKind::Skill | InjectedItemKind::Environment
            )
        });
        let vcs_summary = resolve_turn_vcs_summary(dispatch).await;
        let workspace_env_item = build_workspace_environment_item(
            dispatch.ctx.conversation.kind,
            &dispatch.lease,
            vcs_summary.as_deref(),
        )?;
        let latest_env = latest_announced_item_content(
            &dispatch.ctx.blocks,
            InjectedItemKind::Environment,
            WORKSPACE_ENVIRONMENT_ITEM_ID,
        );
        let include_workspace_env = latest_env != Some(workspace_env_item.content.as_str());
        let unannounced_skills = self
            .resolve_unannounced_turn_skills(dispatch, &announced)
            .await?;
        let unannounced_guidance = self
            .resolve_unannounced_subagent_guidance(
                dispatch.trailing_prompt.notified_subagent_ids(),
                direct_subagents,
                &announced,
            )
            .await;

        let mut skill_items =
            Vec::with_capacity(unannounced_skills.len() + usize::from(include_workspace_env));
        if include_workspace_env {
            skill_items.push(workspace_env_item);
        }
        skill_items.extend(build_skill_injection_items(&unannounced_skills));

        let mut new_blocks = Vec::new();
        if !skill_items.is_empty() {
            let phase = if has_announced_session_context {
                SkillInjectionPhase::TurnAddendum
            } else {
                SkillInjectionPhase::SessionStart
            };
            new_blocks.push(NewBlock::visible(BlockPayload::SkillInjection {
                phase,
                items: skill_items,
            }));
        }
        if !unannounced_guidance.is_empty() {
            new_blocks.push(NewBlock::visible(BlockPayload::SkillInjection {
                phase: SkillInjectionPhase::ModelGuidance,
                items: build_model_guidance_items(&unannounced_guidance),
            }));
        }
        if new_blocks.is_empty() {
            return Ok(());
        }

        let store = Arc::clone(&self.store);
        let reloaded_blocks = task::spawn_blocking(move || {
            let ids = store
                .append_blocks(conv_id, &new_blocks)
                .map_err(|source| ManagerRunnerError::AppendBlocks { source })?;
            debug!(
                conversation_id = conv_id.as_i64(),
                blocks_appended = ids.len(),
                "persisted skill injection blocks before turn dispatch"
            );
            store
                .list_blocks(conv_id)
                .map_err(|source| ManagerRunnerError::LoadBlocks { source })
        })
        .await
        .map_err(|source| ManagerRunnerError::BlockingTask {
            operation: "persist turn skill injections",
            source,
        })??;

        dispatch.ctx.blocks = reloaded_blocks;
        if let Some(updated_trailing) = extract_trailing_user_prompt(&dispatch.ctx.blocks) {
            dispatch.trailing_prompt = updated_trailing;
        }
        let scope = dispatch
            .ctx
            .conversation
            .project_id
            .clone()
            .map_or(ChangeScope::Scratch, ChangeScope::Project);
        self.bus
            .push(ChangeSignal::scoped(ChangeTopic::Ledger, scope));
        Ok(())
    }

    pub(super) async fn persist_waiting_turn_model_guidance(
        &self,
        conversation: &Conversation,
        blocks: &[Block],
        notified_subagent_ids: &[SubagentId],
    ) -> WaitingGuidancePersistOutcome {
        if notified_subagent_ids.is_empty() {
            return WaitingGuidancePersistOutcome::NotNeeded;
        }
        let Some(models) = self.load_subagent_models(notified_subagent_ids).await else {
            return WaitingGuidancePersistOutcome::Aborted;
        };
        let all_guidance = beamshift_skills::resolve_guidance_for_models(
            models
                .iter()
                .map(beamshift_harness::CanonicalModelSlug::as_str),
        );
        if all_guidance.is_empty() {
            return WaitingGuidancePersistOutcome::NotNeeded;
        }
        let initial_announced = announced_injection_keys(blocks);
        if filter_unannounced_model_guidance(all_guidance.iter().copied(), &initial_announced)
            .is_empty()
        {
            return WaitingGuidancePersistOutcome::NotNeeded;
        }
        let conv_id = conversation.id;
        let shutdown = self.shutdown.clone();
        let cas_result = self
            .run_store_op(
                conv_id,
                "persist waiting-turn model guidance skill injection",
                move |store| {
                    loop {
                        if shutdown.is_cancelled() {
                            return Ok(WaitingGuidanceCasResult::Aborted);
                        }
                        let Some(current_conv) = store.get_conversation(conv_id)? else {
                            return Ok(WaitingGuidanceCasResult::Aborted);
                        };
                        let current_blocks = store.list_blocks(conv_id)?;
                        let announced = announced_injection_keys(&current_blocks);
                        let unannounced = filter_unannounced_model_guidance(
                            all_guidance.iter().copied(),
                            &announced,
                        );
                        if unannounced.is_empty() {
                            return Ok(WaitingGuidanceCasResult::AlreadyAnnounced(current_blocks));
                        }
                        let guidance_block = NewBlock::visible(BlockPayload::SkillInjection {
                            phase: SkillInjectionPhase::ModelGuidance,
                            items: build_model_guidance_items(&unannounced),
                        });
                        let observed = crate::manager_conversation::observed_state(
                            &current_conv,
                            &current_blocks,
                        );
                        match store.append_blocks_if_unchanged(
                            conv_id,
                            observed,
                            &[guidance_block],
                        )? {
                            CasOutcome::Appended(ids) => {
                                debug!(
                                    conversation_id = conv_id.as_i64(),
                                    blocks_appended = ids.len(),
                                    "persisted waiting-turn model guidance block"
                                );
                                let updated = store.list_blocks(conv_id)?;
                                return Ok(WaitingGuidanceCasResult::Committed(updated));
                            }
                            CasOutcome::Stale { .. } => {
                                std::thread::yield_now();
                            }
                        }
                    }
                },
            )
            .await;

        match cas_result {
            Some(WaitingGuidanceCasResult::Committed(updated_blocks)) => {
                let scope = conversation
                    .project_id
                    .clone()
                    .map_or(ChangeScope::Scratch, ChangeScope::Project);
                self.bus
                    .push(ChangeSignal::scoped(ChangeTopic::Ledger, scope));
                WaitingGuidancePersistOutcome::Committed(updated_blocks)
            }
            Some(WaitingGuidanceCasResult::AlreadyAnnounced(current_blocks)) => {
                WaitingGuidancePersistOutcome::Committed(current_blocks)
            }
            Some(WaitingGuidanceCasResult::Aborted) | None => {
                WaitingGuidancePersistOutcome::Aborted
            }
        }
    }

    async fn load_subagent_models(
        &self,
        ids: &[SubagentId],
    ) -> Option<Vec<beamshift_harness::CanonicalModelSlug>> {
        let store = Arc::clone(&self.store);
        let harnesses = Arc::clone(&self.harnesses);
        let owned_ids = ids.to_vec();
        match task::spawn_blocking(move || {
            let aliases = match ModelAliasIndex::load(&store) {
                Ok(aliases) => aliases,
                Err(err) => {
                    warn!(%err, "failed to load model aliases for subagent guidance");
                    return None;
                }
            };
            let mut models = Vec::new();
            for id in owned_ids {
                match store.get_subagent(id) {
                    Ok(Some(run)) if run.status != SubagentStatus::Running => {
                        models.push(aliases.resolve_canonical_slug(
                            &harnesses,
                            &run.harness,
                            &run.model,
                        ));
                    }
                    Ok(Some(_) | None) => {}
                    Err(err) => {
                        warn!(
                            subagent_id = id.as_i64(),
                            %err,
                            "failed to load subagent record for model guidance"
                        );
                        return None;
                    }
                }
            }
            Some(models)
        })
        .await
        {
            Ok(models) => models,
            Err(err) => {
                warn!(%err, "failed to load subagent models for guidance injection");
                None
            }
        }
    }
}
