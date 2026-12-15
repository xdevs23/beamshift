// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::path::{Component, Path, PathBuf};

use beamshift_agent_protocol::TurnAttachment;
use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
use beamshift_core::attachment::StoredAttachment;
use beamshift_core::ledger::{Block, BlockId, BlockPayload, Role};
use beamshift_core::manager_catalog::CatalogModel;
use beamshift_core::project::{Project, ProjectSourceKind};
use beamshift_ledger::agency::Agency;
use tracing::{debug, warn};

use crate::harness_policy::HarnessPolicy;
use crate::manager_attachments::WORKSPACE_ATTACHMENTS_DIR;
use crate::manager_catalog::{ConversationConfig, effort_to_wire, resolve_config};
use crate::manager_records::{active_conversation_config, latest_conversation_config_for_harness};
use crate::manager_vm::MANAGER_PROJECT_MOUNT_PATH;

use super::TurnContext;
use super::error::ManagerRunnerError;

pub(super) struct ResolvedTurnConfig {
    pub(super) harness: HarnessId,
    pub(super) model: String,
    pub(super) effort: ReasoningEffortLevel,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum SessionSeed {
    ContinueNative,
    PriorTranscript,
    HandoffSummary(String),
}

pub(super) struct TrailingUserPrompt {
    split_idx: usize,
    latest_prompt: String,
    attachments: Vec<StoredAttachment>,
}

fn ensure_turn_harness_usable(
    harnesses: &HarnessPolicy,
    allowed_harnesses: &[HarnessId],
    harness: &HarnessId,
) -> Result<(), ManagerRunnerError> {
    if !harnesses.is_registered(harness) {
        return Err(ManagerRunnerError::UnknownHarness {
            harness: harness.clone(),
        });
    }
    if !allowed_harnesses.contains(harness) {
        return Err(ManagerRunnerError::HarnessConsentRequired {
            harness: harness.clone(),
            display_name: harnesses.display_name(harness).to_owned(),
        });
    }
    Ok(())
}

pub(super) fn resolve_turn_config(
    harnesses: &HarnessPolicy,
    ctx: &TurnContext,
) -> Result<ResolvedTurnConfig, ManagerRunnerError> {
    if let Some(cfg) = active_conversation_config(&ctx.blocks) {
        ensure_turn_harness_usable(harnesses, &ctx.allowed_harnesses, &cfg.harness)?;
        return Ok(ResolvedTurnConfig {
            harness: cfg.harness,
            model: cfg.model,
            effort: effort_to_wire(cfg.reasoning_effort),
        });
    }
    let pinned_harness = match ctx
        .existing_session
        .as_ref()
        .filter(|session| session.harness_session_id.is_some())
    {
        Some(session) => {
            ensure_turn_harness_usable(harnesses, &ctx.allowed_harnesses, &session.harness)?;
            Some(&session.harness)
        }
        None => None,
    };
    let config = resolve_config(harnesses, &ctx.models, None, pinned_harness, None, None)
        .map_err(|source| ManagerRunnerError::ConfigSelection { source })?;
    ensure_turn_harness_usable(harnesses, &ctx.allowed_harnesses, &config.harness)?;
    Ok(ResolvedTurnConfig {
        harness: config.harness,
        model: config.model,
        effort: effort_to_wire(config.reasoning_effort),
    })
}

pub(super) fn resolve_prior_harness_config(
    harnesses: &HarnessPolicy,
    ctx: &TurnContext,
    harness: &HarnessId,
) -> Option<ResolvedTurnConfig> {
    let config = if let Some(cfg) = latest_conversation_config_for_harness(&ctx.blocks, harness) {
        match resolve_config(
            harnesses,
            &ctx.models,
            Some(&cfg),
            Some(harness),
            Some(&cfg.model),
            Some(effort_to_wire(cfg.reasoning_effort)),
        ) {
            Ok(resolved) => resolved,
            Err(err) => {
                debug!(
                    %harness,
                    model = %cfg.model,
                    error = &err as &dyn Error,
                    "prior harness model and effort rejected; retrying with default effort"
                );
                match resolve_config(
                    harnesses,
                    &ctx.models,
                    None,
                    Some(harness),
                    Some(&cfg.model),
                    None,
                ) {
                    Ok(resolved) => resolved,
                    Err(model_err) => {
                        warn!(
                            %harness,
                            model = %cfg.model,
                            error = &model_err as &dyn Error,
                            "prior harness model unavailable in catalog; falling back to default harness model"
                        );
                        resolve_default_harness_config(harnesses, &ctx.models, harness)?
                    }
                }
            }
        }
    } else {
        resolve_default_harness_config(harnesses, &ctx.models, harness)?
    };
    Some(ResolvedTurnConfig {
        harness: config.harness,
        model: config.model,
        effort: effort_to_wire(config.reasoning_effort),
    })
}

fn resolve_default_harness_config(
    harnesses: &HarnessPolicy,
    models: &[CatalogModel],
    harness: &HarnessId,
) -> Option<ConversationConfig> {
    match resolve_config(harnesses, models, None, Some(harness), None, None) {
        Ok(resolved) => Some(resolved),
        Err(err) => {
            warn!(
                %harness,
                error = &err as &dyn Error,
                "failed to resolve default catalog model for prior harness"
            );
            None
        }
    }
}

pub(super) fn resolve_project_git_dir(project: &Project) -> Option<PathBuf> {
    if let Some(managed) = project.managed_git_dir()
        && managed.is_dir()
    {
        return Some(managed.to_path_buf());
    }
    let dot_git = Path::new(&project.root_path).join(".git");
    dot_git.is_dir().then_some(dot_git)
}

pub(super) fn resolve_project_dir(project: &Project) -> Option<PathBuf> {
    if project.source_kind != ProjectSourceKind::Local || project.root_path.trim().is_empty() {
        return None;
    }
    Some(PathBuf::from(&project.root_path))
}

pub(super) fn manager_system_prompt(has_git_repo: bool, has_project_dir: bool) -> String {
    let mut prompt = String::from(
        "You are the Project Manager for this project. Use the Beamshift project board MCP tools to inspect and manage milestones, tasks, comments, requests, and drafts. You may mark subtasks done after review; top-level tasks remain user-confirmed. Do not run host commands or launch subagents.",
    );
    if has_project_dir {
        prompt.push_str(" A read-only view of the project's local working tree is mounted at ");
        prompt.push_str(MANAGER_PROJECT_MOUNT_PATH);
        prompt.push_str("; inspect source files there read-only.");
    }
    if has_git_repo {
        prompt.push_str(
            " A read-only Git mirror of the project repository is mounted at /repo.git; inspect code or history with read-only git commands against it.",
        );
    }
    prompt
}

pub(super) fn first_trailing_user_block_id(blocks: &[Block]) -> Option<BlockId> {
    let (split_idx, _, _) = trailing_user_segments(blocks)?;
    blocks.get(split_idx).map(|block| block.id)
}

pub(super) fn extract_trailing_user_prompt(blocks: &[Block]) -> Option<TrailingUserPrompt> {
    let (split_idx, user_segments, attachments) = trailing_user_segments(blocks)?;
    Some(TrailingUserPrompt {
        split_idx,
        latest_prompt: user_segments.join("\n\n"),
        attachments,
    })
}

pub(super) fn build_turn_attachments(
    workspace_dir: &Path,
    trailing: &TrailingUserPrompt,
) -> Result<Vec<TurnAttachment>, ManagerRunnerError> {
    let workspace_str = workspace_dir
        .to_str()
        .ok_or(ManagerRunnerError::InvalidPathEncoding { kind: "workspace" })?;
    let attachments_dir = Path::new(workspace_str).join(WORKSPACE_ATTACHMENTS_DIR);
    let mut out = Vec::with_capacity(trailing.attachments.len());
    for attachment in &trailing.attachments {
        if !is_single_safe_filename(&attachment.storage_name) {
            return Err(ManagerRunnerError::InvalidAttachmentName {
                name: attachment.storage_name.clone(),
            });
        }
        let full_path = attachments_dir.join(&attachment.storage_name);
        let path = full_path
            .to_str()
            .ok_or(ManagerRunnerError::InvalidPathEncoding { kind: "attachment" })?
            .to_owned();
        out.push(TurnAttachment {
            path,
            display_name: attachment.display_name.clone(),
            media_type: attachment.media_type.clone(),
            size_bytes: attachment.size_bytes,
        });
    }
    Ok(out)
}

fn is_single_safe_filename(name: &str) -> bool {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return false;
    }
    let mut components = Path::new(name).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

pub(super) fn build_turn_prompt(
    blocks: &[Block],
    trailing: &TrailingUserPrompt,
    seed: &SessionSeed,
) -> String {
    match seed {
        SessionSeed::ContinueNative => trailing.latest_prompt.clone(),
        SessionSeed::PriorTranscript => {
            let transcript = format_prior_transcript(&blocks[..trailing.split_idx]);
            if transcript.is_empty() {
                return trailing.latest_prompt.clone();
            }
            if trailing.latest_prompt.trim().is_empty() {
                format!("Here is the prior conversation history for context:\n\n{transcript}")
            } else {
                format!(
                    "Here is the prior conversation history for context:\n\n{transcript}\n\nContinue the conversation and respond to the latest user message:\n\n{}",
                    trailing.latest_prompt
                )
            }
        }
        SessionSeed::HandoffSummary(summary) => {
            if trailing.latest_prompt.trim().is_empty() {
                format!(
                    "This conversation is being handed off from a previous model session. Here is the compacted summary of the earlier conversation:\n\n{summary}"
                )
            } else {
                format!(
                    "This conversation is being handed off from a previous model session. Here is the compacted summary of the earlier conversation:\n\n{summary}\n\nContinue the conversation directly and respond to the latest user message:\n\n{}",
                    trailing.latest_prompt
                )
            }
        }
    }
}

fn trailing_user_segments(blocks: &[Block]) -> Option<(usize, Vec<&str>, Vec<StoredAttachment>)> {
    let mut user_segments = Vec::new();
    let mut attachments = Vec::new();
    let mut split_idx = blocks.len();
    for (index, block) in blocks.iter().enumerate().rev() {
        if block.frontier_transparent() {
            continue;
        }
        match &block.payload {
            BlockPayload::Text {
                role: Role::User,
                content,
                ..
            } => {
                user_segments.push(content.as_str());
                split_idx = index;
            }
            BlockPayload::Attachment {
                role: Role::User,
                attachment,
                ..
            } => {
                attachments.push(attachment.clone());
                split_idx = index;
            }
            _ => break,
        }
    }
    if user_segments.is_empty() && attachments.is_empty() {
        return None;
    }
    user_segments.reverse();
    attachments.reverse();
    Some((split_idx, user_segments, attachments))
}

fn format_prior_transcript(blocks: &[Block]) -> String {
    let mut parts = Vec::new();
    for block in blocks {
        if !block.frontend_visible {
            continue;
        }
        match &block.payload {
            BlockPayload::Text {
                role: Role::User,
                content,
                ..
            } if !content.trim().is_empty() => {
                parts.push(format!("User:\n{}", content.trim()));
            }
            BlockPayload::Attachment {
                role: Role::User,
                attachment,
                ..
            } => {
                parts.push(format!(
                    "User:\n[Attached file: {} ({}, {} bytes) at {}/{}]",
                    attachment.display_name,
                    attachment.media_type,
                    attachment.size_bytes,
                    WORKSPACE_ATTACHMENTS_DIR,
                    attachment.storage_name
                ));
            }
            BlockPayload::Text {
                role: Role::Assistant,
                content,
                ..
            } if !content.trim().is_empty() => {
                parts.push(format!("Assistant:\n{}", content.trim()));
            }
            _ => {}
        }
    }
    parts.join("\n\n")
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fmt;
    use std::fs;
    use std::path::PathBuf;

    use beamshift_confined_fs::resolve_existing_path;
    use beamshift_contracts::{HarnessId, InvalidHarnessId};
    use beamshift_core::project::{Project, ProjectId, ProjectSourceKind};
    use beamshift_harness::HarnessLayerError;
    use uuid::Uuid;

    use super::super::error::ManagerRunnerError;
    use super::{manager_system_prompt, resolve_project_dir};
    use crate::fs_browse::{FsBrowseError, validate_project_directory};
    use crate::harness_policy::test_support::test_harness_policy;
    use crate::manager_vm::validate_project_mount_dir;

    #[derive(Debug)]
    enum PromptTestError {
        Io(std::io::Error),
        Browse(FsBrowseError),
        Layer(HarnessLayerError),
        InvalidId(InvalidHarnessId),
        Runner(Box<ManagerRunnerError>),
        MissingTrailingPrompt,
    }

    impl fmt::Display for PromptTestError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Io(err) => err.fmt(formatter),
                Self::Browse(err) => err.fmt(formatter),
                Self::Layer(err) => err.fmt(formatter),
                Self::InvalidId(err) => err.fmt(formatter),
                Self::Runner(err) => err.fmt(formatter),
                Self::MissingTrailingPrompt => formatter.write_str("expected trailing user prompt"),
            }
        }
    }

    impl Error for PromptTestError {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            match self {
                Self::Io(err) => Some(err),
                Self::Browse(err) => Some(err),
                Self::Layer(err) => Some(err),
                Self::InvalidId(err) => Some(err),
                Self::Runner(err) => Some(err),
                Self::MissingTrailingPrompt => None,
            }
        }
    }

    impl From<std::io::Error> for PromptTestError {
        fn from(err: std::io::Error) -> Self {
            Self::Io(err)
        }
    }

    impl From<FsBrowseError> for PromptTestError {
        fn from(err: FsBrowseError) -> Self {
            Self::Browse(err)
        }
    }

    impl From<HarnessLayerError> for PromptTestError {
        fn from(err: HarnessLayerError) -> Self {
            Self::Layer(err)
        }
    }

    impl From<InvalidHarnessId> for PromptTestError {
        fn from(err: InvalidHarnessId) -> Self {
            Self::InvalidId(err)
        }
    }

    impl From<ManagerRunnerError> for PromptTestError {
        fn from(err: ManagerRunnerError) -> Self {
            Self::Runner(Box::new(err))
        }
    }

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(prefix: &str) -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
            fs::create_dir_all(&path)?;
            Ok(Self { path })
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.path) {
                tracing::warn!(
                    path = %self.path.display(),
                    %err,
                    "failed to clean up test temp directory"
                );
            }
        }
    }

    fn local_project(root: &str) -> Project {
        Project {
            id: ProjectId::new("proj-test"),
            name: String::from("Test"),
            root_path: root.to_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn manager_system_prompt_matches_mount_flags_without_host_paths() {
        let none = manager_system_prompt(false, false);
        assert!(!none.contains("/project"));
        assert!(!none.contains("/repo.git"));
        assert!(!none.contains("/home/"));
        assert!(!none.contains("/tmp/"));

        let git_only = manager_system_prompt(true, false);
        assert!(!git_only.contains("/project"));
        assert!(git_only.contains("/repo.git"));

        let project_only = manager_system_prompt(false, true);
        assert!(project_only.contains("/project"));
        assert!(!project_only.contains("/repo.git"));

        let both = manager_system_prompt(true, true);
        assert!(both.contains("/project"));
        assert!(both.contains("/repo.git"));
    }

    #[test]
    fn project_mount_validation_blocks_data_dir_overlap_and_control_chars()
    -> Result<(), PromptTestError> {
        let base = TempDirGuard::new("beamshift-prompt-test")?;
        let data_dir = base.path.join("data");
        let sessions_dir = data_dir.join("sessions");
        let sibling_project = base.path.join("repo");
        fs::create_dir_all(&sessions_dir)?;
        fs::create_dir_all(&sibling_project)?;

        let expected_sibling = resolve_existing_path(&sibling_project)?;
        assert_eq!(
            resolve_project_dir(&local_project(&sibling_project.to_string_lossy())),
            Some(sibling_project.clone())
        );
        assert_eq!(resolve_project_dir(&local_project("   ")), None);

        let mut managed = local_project(&sibling_project.to_string_lossy());
        managed.source_kind = ProjectSourceKind::ManagedGit;
        assert_eq!(resolve_project_dir(&managed), None);

        assert_eq!(
            validate_project_mount_dir(&sibling_project, &data_dir),
            Some(expected_sibling.clone())
        );

        assert_eq!(validate_project_mount_dir(&data_dir, &data_dir), None);
        assert_eq!(validate_project_mount_dir(&sessions_dir, &data_dir), None);
        assert_eq!(validate_project_mount_dir(&base.path, &data_dir), None);

        let missing_data_dir = resolve_existing_path(&base.path)?.join("future-data");
        assert_eq!(
            validate_project_mount_dir(&base.path, &missing_data_dir),
            None
        );

        assert_eq!(
            validate_project_mount_dir(std::path::Path::new("relative/repo"), &data_dir),
            None
        );

        for bad in ["/tmp/a\tb", "/tmp/a\nb", "/tmp/a\rb", "/tmp/a\0b"] {
            assert_eq!(
                validate_project_mount_dir(std::path::Path::new(bad), &data_dir),
                None
            );
            assert!(matches!(
                validate_project_directory(bad, &data_dir),
                Err(FsBrowseError::InvalidPath)
            ));
        }

        let validated = validate_project_directory(&sibling_project.to_string_lossy(), &data_dir)?;
        assert_eq!(PathBuf::from(validated), expected_sibling);
        Ok(())
    }

    #[test]
    fn harness_consent_revoked_pinned_session_returns_consent_required()
    -> Result<(), PromptTestError> {
        use beamshift_core::ledger::{
            Block, BlockId, BlockPayload, Conversation, ConversationId, ReasoningEffort,
        };
        use beamshift_core::manager_catalog::CatalogModel;
        use beamshift_core::manager_session::{HarnessSessionId, ManagerSessionRecord};

        use super::super::TurnContext;
        use super::resolve_turn_config;

        let harnesses = test_harness_policy()?;
        let cc = HarnessId::parse("cc")?;
        let pi = HarnessId::parse("pi")?;
        let removed = HarnessId::parse("removed-harness")?;

        let ctx = TurnContext {
            conversation: Conversation {
                id: ConversationId::new(1),
                project_id: ProjectId::new("proj-test"),
                parent_id: None,
                inherited_block_count: 0,
                last_processed_block_id: 0,
                created_at: 0,
            },
            blocks: Vec::new(),
            git_dir: None,
            project_dir: None,
            existing_session: Some(ManagerSessionRecord {
                conversation_id: ConversationId::new(1),
                harness: cc.clone(),
                harness_session_id: Some(HarnessSessionId::new("cc-sess-1")),
                vm_id: None,
                updated_at: 0,
            }),
            parent_session: None,
            parent_last_block_id: None,
            allowed_harnesses: vec![pi.clone()],
            models: vec![CatalogModel {
                harness: pi.clone(),
                id: String::from("pi-default"),
                name: String::from("Pi Default"),
                context: None,
                default_effort: ReasoningEffort::Medium,
                supported_efforts: vec![ReasoningEffort::Medium],
            }],
        };

        let result = resolve_turn_config(&harnesses, &ctx);
        assert!(matches!(
            result,
            Err(ManagerRunnerError::HarnessConsentRequired { ref harness, ref display_name })
                if harness == &cc && display_name == harnesses.display_name(&cc)
        ));

        let removed_config_ctx = TurnContext {
            blocks: vec![Block {
                id: BlockId::new(1),
                created_at: 1,
                frontend_visible: false,
                payload: BlockPayload::ConversationConfig {
                    harness: removed.as_str().to_owned(),
                    model: String::from("legacy-model"),
                    reasoning_effort: ReasoningEffort::Medium,
                },
            }],
            existing_session: None,
            ..ctx
        };
        let removed_result = resolve_turn_config(&harnesses, &removed_config_ctx);
        assert!(matches!(
            removed_result,
            Err(ManagerRunnerError::UnknownHarness { ref harness }) if harness == &removed
        ));

        let removed_session_ctx = TurnContext {
            blocks: Vec::new(),
            existing_session: Some(ManagerSessionRecord {
                conversation_id: ConversationId::new(1),
                harness: removed.clone(),
                harness_session_id: Some(HarnessSessionId::new("removed-sess-1")),
                vm_id: None,
                updated_at: 0,
            }),
            ..removed_config_ctx
        };
        let removed_session_result = resolve_turn_config(&harnesses, &removed_session_ctx);
        assert!(matches!(
            removed_session_result,
            Err(ManagerRunnerError::UnknownHarness { ref harness }) if harness == &removed
        ));
        Ok(())
    }

    #[test]
    fn compacted_status_is_transparent_to_trailing_prompt_and_ignored_in_transcript()
    -> Result<(), PromptTestError> {
        use beamshift_core::ledger::{
            Block, BlockId, BlockPayload, CompactionCause, Role, StatusKind,
        };

        use super::{SessionSeed, build_turn_prompt, extract_trailing_user_prompt};

        let pi = HarnessId::parse("pi")?;

        let blocks = vec![
            Block {
                id: BlockId::new(1),
                created_at: 1,
                frontend_visible: true,
                payload: BlockPayload::Text {
                    role: Role::User,
                    content: String::from("earlier question"),
                    queued_from: None,
                },
            },
            Block {
                id: BlockId::new(2),
                created_at: 2,
                frontend_visible: true,
                payload: BlockPayload::Status {
                    kind: StatusKind::Compacted {
                        cause: CompactionCause::Automatic,
                    },
                },
            },
            Block {
                id: BlockId::new(3),
                created_at: 3,
                frontend_visible: true,
                payload: BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("earlier answer"),
                    queued_from: None,
                },
            },
            Block {
                id: BlockId::new(4),
                created_at: 4,
                frontend_visible: true,
                payload: BlockPayload::Text {
                    role: Role::User,
                    content: String::from("latest prompt"),
                    queued_from: None,
                },
            },
            Block {
                id: BlockId::new(5),
                created_at: 5,
                frontend_visible: true,
                payload: BlockPayload::Status {
                    kind: StatusKind::Compacted {
                        cause: CompactionCause::Handoff { from_harness: pi },
                    },
                },
            },
        ];

        let trailing =
            extract_trailing_user_prompt(&blocks).ok_or(PromptTestError::MissingTrailingPrompt)?;
        let prompt = build_turn_prompt(&blocks, &trailing, &SessionSeed::PriorTranscript);
        assert!(prompt.contains("earlier question"));
        assert!(prompt.contains("earlier answer"));
        assert!(prompt.contains("latest prompt"));
        assert!(!prompt.contains("automatic"));
        assert!(!prompt.contains("handoff"));
        Ok(())
    }

    #[test]
    fn extracts_trailing_user_attachments_and_projects_prior_attachment_transcript()
    -> Result<(), PromptTestError> {
        use std::path::Path;

        use beamshift_core::attachment::StoredAttachment;
        use beamshift_core::ledger::{Block, BlockId, BlockPayload, Role};

        use super::{
            SessionSeed, build_turn_attachments, build_turn_prompt, extract_trailing_user_prompt,
            first_trailing_user_block_id,
        };

        let earlier_att = StoredAttachment {
            storage_name: String::from("old.pdf"),
            display_name: String::from("old.pdf"),
            media_type: String::from("application/pdf"),
            size_bytes: 1024,
        };
        let latest_att = StoredAttachment {
            storage_name: String::from("screen-abcd1234.png"),
            display_name: String::from("screen.png"),
            media_type: String::from("image/png"),
            size_bytes: 4096,
        };
        let blocks = vec![
            Block {
                id: BlockId::new(1),
                created_at: 1,
                frontend_visible: true,
                payload: BlockPayload::Attachment {
                    role: Role::User,
                    attachment: earlier_att,
                    queued_from: None,
                },
            },
            Block {
                id: BlockId::new(2),
                created_at: 2,
                frontend_visible: true,
                payload: BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("reviewed pdf"),
                    queued_from: None,
                },
            },
            Block {
                id: BlockId::new(3),
                created_at: 3,
                frontend_visible: true,
                payload: BlockPayload::Attachment {
                    role: Role::User,
                    attachment: latest_att,
                    queued_from: None,
                },
            },
        ];

        assert_eq!(first_trailing_user_block_id(&blocks), Some(BlockId::new(3)));
        let trailing =
            extract_trailing_user_prompt(&blocks).ok_or(PromptTestError::MissingTrailingPrompt)?;
        assert_eq!(
            build_turn_prompt(&blocks, &trailing, &SessionSeed::ContinueNative),
            ""
        );
        let turn_atts = build_turn_attachments(Path::new("/workspace/conv-9"), &trailing)?;
        assert_eq!(turn_atts.len(), 1);
        assert_eq!(
            turn_atts[0].path,
            "/workspace/conv-9/attachments/screen-abcd1234.png"
        );
        assert_eq!(turn_atts[0].display_name, "screen.png");
        assert_eq!(turn_atts[0].media_type, "image/png");
        assert_eq!(turn_atts[0].size_bytes, 4096);

        let transcript_prompt =
            build_turn_prompt(&blocks, &trailing, &SessionSeed::PriorTranscript);
        assert!(transcript_prompt.contains("old.pdf"));
        assert!(transcript_prompt.contains("attachments/old.pdf"));
        assert!(transcript_prompt.contains("reviewed pdf"));
        assert!(!transcript_prompt.contains("screen-abcd1234.png"));
        assert!(!transcript_prompt.contains("respond to the attached files"));

        let handoff_prompt = build_turn_prompt(
            &blocks,
            &trailing,
            &SessionSeed::HandoffSummary(String::from("summary text")),
        );
        assert!(handoff_prompt.contains("summary text"));
        assert!(!handoff_prompt.contains("respond to the attached files"));
        Ok(())
    }

    #[test]
    fn build_turn_attachments_rejects_unsafe_names_and_non_utf8_workspace() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        use std::path::Path;

        use beamshift_core::attachment::StoredAttachment;

        use super::super::error::ManagerRunnerError;
        use super::{TrailingUserPrompt, build_turn_attachments};

        let make_trailing = |storage_name: &str| TrailingUserPrompt {
            split_idx: 0,
            latest_prompt: String::new(),
            attachments: vec![StoredAttachment {
                storage_name: storage_name.to_owned(),
                display_name: String::from("file.png"),
                media_type: String::from("image/png"),
                size_bytes: 12,
            }],
        };

        for bad in [
            "",
            ".",
            "..",
            "../secret.png",
            "sub/file.png",
            "sub\\file.png",
            "bad\0.png",
        ] {
            let err = build_turn_attachments(Path::new("/workspace/conv-1"), &make_trailing(bad));
            assert!(
                matches!(err, Err(ManagerRunnerError::InvalidAttachmentName { .. })),
                "expected InvalidAttachmentName for {bad:?}"
            );
        }

        let non_utf8_workspace =
            PathBuf::from(OsString::from_vec(vec![b'/', b't', b'm', b'p', b'/', 0xFF]));
        let err = build_turn_attachments(&non_utf8_workspace, &make_trailing("valid.png"));
        assert!(matches!(
            err,
            Err(ManagerRunnerError::InvalidPathEncoding { kind: "workspace" })
        ));
    }
}
